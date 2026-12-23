//! Edit, fork and stop routes read and write on the inbox writer: holding
//! every WAL reader changes none of their answers.
use super::*;
use crate::application::test_readers::HeldReaders;
use crate::read_refusal::ReadRefusal;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_fork_and_stop_routes_answer_while_every_reader_is_held() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = grapt_store::EventStore::open(&root.path().join("routes.sqlite3"), "routes")?;
    let pool = store.read_pool()?.ok_or("reader pool")?;
    let (app, _driver) = crate::application::test_provider::open(
        root.path(),
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let session = app.create_session_record(&grapt_session::SessionSeed::new(
        app.catalog_snapshot().project.clone(),
        root.path().to_str().ok_or("workspace path")?.to_owned(),
        "route capacity fixture",
    )?)?;
    let prompt: grapt_types::MessageId = "msg_route_prompt".parse()?;
    crate::continuation::promote_test_input(&app.inbox_gateway(), &session, &prompt, "first")?;
    let wire = || WireId::parse(session.as_str().to_owned()).ok_or("session wire id");
    let held = HeldReaders::new(pool)?;

    let begun = tokio::time::Instant::now();
    let forked = app.fork_session_request(session.clone(), decode(json!({}))?);
    // Its acknowledgment never waits out a reader checkout.
    let fork_took = begun.elapsed();
    let rewind = app.preview_rewind(wire()?, decode(json!({"prompts": 1}))?);
    let undo = super::preview_restore(&app, session.clone(), Direction::Undo);
    let stopped = app.hold_after_stop(&session);
    drop(held);

    forked.map_err(|error| format!("fork waited on a reader: {error:?}"))?;
    assert!(
        fork_took < std::time::Duration::from_secs(2),
        "fork waited {fork_took:?} on a reader"
    );
    let rewind = rewind.map_err(|error| format!("rewind preview refused: {error:?}"))?;
    assert_eq!(
        serde_json::to_value(rewind)?["data"]["messageID"],
        prompt.as_str()
    );
    stopped.map_err(|error| format!("the stop's hold was not recorded: {error}"))?;
    // No checkpoint exists, so undo refuses, but with its own answer.
    let undo = format!("{undo:?}");
    for busy in [ReadRefusal::Busy.detail(), "database is busy"] {
        assert!(
            !undo.contains(busy),
            "undo preview waited on a reader: {undo}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_and_stop_dispatch_yield_before_touching_the_writer() -> TestResult {
    use grapt_api::wire::SessionEditApplicationPort;
    let root = tempfile::tempdir()?;
    let store = grapt_store::EventStore::open(&root.path().join("dispatch.sqlite3"), "dispatch")?;
    let (app, _driver) = crate::application::test_provider::open(
        root.path(),
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let session = app.create_session_record(&grapt_session::SessionSeed::new(
        app.catalog_snapshot().project.clone(),
        root.path().to_str().ok_or("workspace path")?.to_owned(),
        "dispatch fixture",
    )?)?;
    let principal = host_principal(root.path(), &app)?;
    // Another owner holds the writer for the whole dispatch.
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (locked, holding) = std::sync::mpsc::channel::<()>();
    let gateway = app.inbox_gateway();
    let holder = std::thread::spawn(move || {
        gateway.exclusive_blocking(move |_held| {
            let _ = locked.send(());
            let _ = released.recv();
        })
    });
    holding.recv()?;
    let dispatcher = std::sync::Arc::clone(&app);
    let dispatched = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::task::spawn_blocking(
            move || -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                let wire = WireId::parse(session.as_str().to_owned()).ok_or("session wire id")?;
                let pending = (
                    dispatcher.session_undo_preview(
                        principal.clone(),
                        wire.clone(),
                        decode(json!({}))?,
                    ),
                    dispatcher.session_rewind_preview(
                        principal.clone(),
                        wire.clone(),
                        decode(json!({"prompts": 1}))?,
                    ),
                    dispatcher.session_reconcile(
                        principal.clone(),
                        wire.clone(),
                        decode(json!({}))?,
                    ),
                    dispatcher.interrupt_with_pending(principal, wire, decode(json!({}))?),
                );
                drop(pending);
                Ok(())
            },
        ),
    )
    .await;
    release.send(())?;
    holder.join().map_err(|_| "inbox holder panicked")??;
    dispatched
        .map_err(|_| "route dispatch blocked on the writer before yielding")??
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// A principal issued by the product's own host authentication.
pub(crate) fn host_principal(
    root: &std::path::Path,
    app: &ServerApplication,
) -> Result<SealedPrincipal, Box<dyn std::error::Error>> {
    use grapt_types::service::{
        Endpoint, EnvironmentReceipt, OwnerReceipt, ProcessId, ServiceGeneration,
        ServiceInstanceId, ServiceRegistrationVersion, ServiceSlotId,
    };
    use grapt_types::ClockAuthority;
    let pid = ProcessId::new(std::process::id()).ok_or("process")?;
    let owner = OwnerReceipt::new(
        ServiceSlotId::new("product").ok_or("slot")?,
        ServiceInstanceId::new("fixture").ok_or("instance")?,
        EnvironmentReceipt::new("test").ok_or("environment")?,
        ServiceGeneration::new(1),
        pid,
        Endpoint::new("http://127.0.0.1:1").ok_or("endpoint")?,
    );
    let registration = grapt_service::RegistrationRecord::new(
        owner,
        ServiceRegistrationVersion::new("0.1.0").ok_or("version")?,
        app.clock.now(),
    )?;
    std::fs::write(root.join("registration"), registration.encode())?;
    let service = crate::compose_host::product_service(
        &crate::compose_host::host_limits()?,
        &crate::input::Credential {
            username: "fixture".into(),
            secret: "secret".into(),
        },
        pid,
        &crate::input::read_config(&root.join("service.conf"), "fixture")?,
        None,
    )?;
    service
        .authenticate_credential(&grapt_api::PresentedCredential::new(
            "Basic Zml4dHVyZTpzZWNyZXQ=",
        ))
        .map_err(|error| format!("fixture authentication failed: {error:?}").into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_behind_another_writers_lock_answers_503_and_copies_nothing() -> TestResult {
    let root = tempfile::tempdir()?;
    let database = root.path().join("locked.sqlite3");
    let store = grapt_store::EventStore::open(&database, "locked")?;
    let (app, _driver) = crate::application::test_provider::open(
        root.path(),
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let session = app.create_session_record(&grapt_session::SessionSeed::new(
        app.catalog_snapshot().project.clone(),
        root.path().to_str().ok_or("workspace path")?.to_owned(),
        "locked fork fixture",
    )?)?;
    let host = grapt_api::PreparedApiHost::new(
        crate::compose_host::bind_loopback().await?,
        fork_service(root.path(), &app)?,
        crate::compose_host::host_limits()?,
        std::sync::Arc::new(grapt_api::TokioDeadlineDriver),
    )?
    .start();
    let address = host.ready().observed_address();
    let path = format!("/api/session/{session}/fork");
    app.on_writer(|inbox| {
        inbox
            .store()
            .connection()
            .busy_timeout(std::time::Duration::ZERO)
    })??;
    let competitor = rusqlite::Connection::open(&database)?;
    let rows = |connection: &rusqlite::Connection| -> rusqlite::Result<i64> {
        connection.query_row("SELECT COUNT(*) FROM event", [], |row| row.get(0))
    };
    let before = rows(&competitor)?;
    competitor.execute_batch("BEGIN IMMEDIATE")?;
    let refused = post(address, &path).await;
    competitor.execute_batch("ROLLBACK")?;
    let refused = refused?.to_ascii_lowercase();
    assert!(
        refused.starts_with("http/1.1 503") && refused.contains("retry-after: 1\r\n"),
        "a locked fork was not a retryable 503: {refused}"
    );
    assert_eq!(
        rows(&competitor)?,
        before,
        "a refused fork left rows behind"
    );
    let forked = post(address, &path).await?;
    assert!(
        forked.starts_with("HTTP/1.1 200"),
        "the fork did not succeed after the lock: {forked}"
    );
    Ok(())
}

/// The product's authenticated service over `app`, with a fixture login.
fn fork_service(
    root: &std::path::Path,
    app: &std::sync::Arc<ServerApplication>,
) -> Result<grapt_api::AuthenticatedApiService, Box<dyn std::error::Error>> {
    let ports =
        crate::compose::ServerComposition::ready(app.clone(), app.clone(), app.hub.clone(), None);
    Ok(crate::compose_host::product_service(
        &crate::compose_host::host_limits()?,
        &crate::input::Credential {
            username: "fixture".into(),
            secret: "secret".into(),
        },
        grapt_types::service::ProcessId::new(std::process::id()).ok_or("process")?,
        &crate::input::read_config(&root.join("service.conf"), "fixture")?,
        Some(ports),
    )?)
}

async fn post(address: std::net::SocketAddr, path: &str) -> Result<String, std::io::Error> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    stream.write_all(format!(
        "POST {path} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Basic Zml4dHVyZTpzZWNyZXQ=\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
    ).as_bytes()).await?;
    let mut response = Vec::new();
    stream.take(1024 * 1024).read_to_end(&mut response).await?;
    Ok(String::from_utf8_lossy(&response).into_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forced_shutdown_keeps_the_stop_fence_until_its_hold_commits() -> TestResult {
    use std::time::Duration;
    let root = tempfile::tempdir()?;
    let database = root.path().join("stop.sqlite3");
    let store = grapt_store::EventStore::open(&database, "stop")?;
    let (app, mut driver) = crate::application::test_provider::open(
        root.path(),
        store,
        &crate::production::tests::projection_target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    let session = app.create_session_record(&grapt_session::SessionSeed::new(
        app.catalog_snapshot().project.clone(),
        root.path().to_str().ok_or("workspace path")?.to_owned(),
        "stop hold fixture",
    )?)?;
    let principal = host_principal(root.path(), &app)?;
    // The hold outwaits the drain allowance instead of failing busy.
    app.on_writer(|inbox| {
        inbox
            .store()
            .connection()
            .busy_timeout(Duration::from_secs(30))
    })??;
    let competitor = rusqlite::Connection::open(&database)?;
    let holds = |connection: &rusqlite::Connection| -> rusqlite::Result<i64> {
        let sql = "SELECT COUNT(*) FROM event WHERE id LIKE 'evt_native_pause_%'";
        connection.query_row(sql, [], |row| row.get(0))
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let mut run =
        tokio::spawn(async move { driver.run_until(async move { drop(stopped.await) }).await });
    // The driver's startup index build settles before the lock is taken.
    let indexed = "SELECT COUNT(*) FROM sqlite_master WHERE name='mailbox_message_debt_idx'";
    witness("the startup index build", || {
        Ok(competitor.query_row(indexed, [], |row| row.get::<_, i64>(0))? == 1)
    })
    .await?;
    // Writer work queued before this point has finished.
    app.on_writer(|_| ())?;
    competitor.execute_batch("BEGIN IMMEDIATE")?;
    let wire = WireId::parse(session.as_str().to_owned()).ok_or("session wire id")?;
    // A parked wake sees the stop's hold begin on the driver.
    let waiter = app.coordination.wake_slots.reserve(&session)?;
    let mut cancelled = waiter.cancellation();
    let route = tokio::spawn(app.interrupt_with_pending(principal, wire, decode(json!({}))?));
    tokio::time::timeout(
        Duration::from_secs(5),
        cancelled.wait_for(|cancelled| *cancelled),
    )
    .await??;
    drop(waiter);
    stop.send(()).map_err(|()| "driver ended before shutdown")?;
    // Past the drain allowance, the driver aborts and joins the stop's task.
    let joined = tokio::time::timeout(Duration::from_secs(11), &mut run).await;
    let (answered, before) = (route.is_finished(), holds(&competitor)?);
    competitor.execute_batch("ROLLBACK")?;
    assert!(!answered, "the stop answered before its hold");
    assert!(joined.is_err(), "shutdown joined the stop before its hold");
    assert_eq!(before, 0, "a hold committed behind the lock");
    drop(tokio::time::timeout(Duration::from_secs(20), run).await?);
    assert_eq!(holds(&competitor)?, 1, "the hold was not durable at join");
    Ok(())
}

/// Wait up to five seconds for `ready`.
async fn witness(
    what: &str,
    mut ready: impl FnMut() -> Result<bool, Box<dyn std::error::Error>>,
) -> TestResult {
    for _ in 0..500 {
        if ready()? {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Err(format!("{what} never happened").into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_and_undo_routes_use_service_root_not_workspace() -> TestResult {
    use crate::application::{selection, test_provider};
    use crate::subagent::{admit_with_options, ChildOptions};
    let (workspace, service) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let (ws, sr) = (workspace.path(), service.path());
    let store = grapt_store::EventStore::open(&ws.join("r.sqlite3"), "sr")?;
    let target = crate::production::tests::projection_target()?;
    let plugins = crate::plugin_runtime::PluginRuntime::compose(sr);
    let (app, _d) = test_provider::open(
        ws,
        store,
        &target,
        crate::application::event_hub()?,
        plugins,
    )?;
    let base = std::fs::read_to_string(ws.join("service.conf"))?;
    std::fs::write(
        ws.join("service.conf"),
        format!("{base}permission_preset=bogus\n"),
    )?;
    std::fs::write(
        sr.join("service.conf"),
        format!("{base}permission_preset=inspect\n"),
    )?;
    let dir = ws.to_str().ok_or("ws")?.to_owned();
    let seed = grapt_session::SessionSeed::new(app.catalog_snapshot().project.clone(), dir, "sr")?;
    let session = app.create_session_record(&seed)?;
    let cred = grapt_api::PresentedCredential::new("Basic Zml4dHVyZTpzZWNyZXQ=");
    let who = fork_service(sr, &app)?
        .authenticate_credential(&cred)
        .map_err(|e| format!("{e:?}"))?;
    let wid = WireId::parse(session.as_str().to_owned()).ok_or("wire")?;
    let req = decode(json!({"action": "fs.modify", "resources": ["a.txt"]}))?;
    let resp = crate::permission::create(&app, who, wid, req)
        .await
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(serde_json::to_value(resp)?["data"]["effect"], "deny");
    selection::preset(&app, session.clone(), decode(json!({"preset": "plan"}))?)
        .map_err(|e| format!("{e:?}"))?;
    let rec = context::session_record(&app, &session).map_err(|e| format!("{e:?}"))?;
    assert!(matches!(
        super::refuse_plan(&app, &rec, Direction::Undo),
        Err(Error::InvalidRequest(_))
    ));
    let _workspace = app
        .undo_workspace(&session, ws)
        .map_err(|e| format!("{e:?}"))?;
    assert!(!ws.join("checkpoints").exists());
    let agent = grapt_types::AgentId::new("agt_live_headless1").ok_or("agent")?;
    let opts = ChildOptions::new(grapt_session::subagent::SubagentMode::Foreground);
    let admitted = admit_with_options(&app, &session, &agent, "sr-child", None, &opts)
        .map_err(|e| format!("{e:?}"))?;
    let child = context::session_record(&app, &admitted.session).map_err(|e| format!("{e:?}"))?;
    assert_eq!(child.preset.as_deref(), Some("inspect"));
    Ok(())
}
