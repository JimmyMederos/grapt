use super::*;
use crate::tools::diagnostics::document;
use grapt_tools::diagnostics::protocol;
use serde_json::json;
use std::error::Error;

const SERVER: &str = include_str!("../../../../tests/fixtures/lsp_daemon.py");

fn fixture(root: &Path) -> Result<config::Entry, Box<dyn Error>> {
    let script = root.join("server.py");
    std::fs::write(&script, SERVER)?;
    Ok(config::Entry {
        command: vec![
            if cfg!(windows) { "python" } else { "python3" }.to_owned(),
            script
                .to_str()
                .ok_or("fixture path is not UTF-8")?
                .to_owned(),
        ],
        environment: [
            ("LSP_STARTS", "starts"),
            ("LSP_OPENS", "opens"),
            ("LSP_EVENTS", "events"),
            ("LSP_EXIT_MARKER", "exits"),
        ]
        .into_iter()
        .map(|(name, file)| (name.into(), root.join(file).to_string_lossy().into_owned()))
        .collect(),
        ..Default::default()
    })
}

fn diagnostic(
    root: &Path,
    entry: &config::Entry,
    text: &[u8],
) -> Result<protocol::Operation, Box<dyn Error>> {
    let relative = Path::new("unit.lsp");
    std::fs::write(root.join(relative), text)?;
    Ok(protocol::Operation::Diagnostics(vec![document(
        root, relative, text, entry,
    )?]))
}

async fn call(
    pool: &Pool,
    launch: &Launch,
    operation: protocol::Operation,
) -> Result<Value, ProcessError> {
    let (_source, cancellation) = ToolCancellation::channel();
    pool.request(
        launch.clone(),
        operation,
        Instant::now() + Duration::from_secs(8),
        &cancellation,
        Start::Authorized,
    )
    .await
}

#[tokio::test]
async fn warm_stdio_latency_idle_reap_and_drop() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let root = &temp.path().canonicalize()?;
    let entry = fixture(root)?;
    let launch = Launch::resolve(root, root, &[], &entry)?.uncontained();
    let pool = Pool {
        idle: Duration::from_millis(400),
        ..Pool::default()
    };
    let first = call(&pool, &launch, diagnostic(root, &entry, b"initial")?).await?;
    assert_eq!(first[0]["items"][0]["message"], "initial");

    let start = Instant::now();
    let latest = call(&pool, &launch, diagnostic(root, &entry, b"updated")?).await?;
    let elapsed = start.elapsed();
    eprintln!("warm diagnostics: {elapsed:?}");
    assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");
    assert_eq!(latest[0]["items"][0]["message"], "updated");

    for method in ["definition", "references", "hover", "documentSymbol"] {
        let query = protocol::Operation::Navigation {
            document: document(root, Path::new("unit.lsp"), b"updated", &entry)?,
            method: match method {
                "definition" => "textDocument/definition",
                "references" => "textDocument/references",
                "hover" => "textDocument/hover",
                _ => "textDocument/documentSymbol",
            },
            position: (method != "documentSymbol").then_some((0, 0)),
        };
        let start = Instant::now();
        assert!(!call(&pool, &launch, query).await?.is_null());
        let elapsed = start.elapsed();
        eprintln!("warm {method}: {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(100),
            "{method}: {elapsed:?}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(root.join("starts"))?
            .lines()
            .count(),
        1
    );

    let mut idle_worker = pool.worker(launch.clone(), Start::Authorized)?;
    let _settled = tokio::time::timeout(Duration::from_secs(6), idle_worker.outcome()).await?;
    assert_eq!(
        std::fs::read_to_string(root.join("exits"))?.lines().count(),
        1
    );
    assert_absent(root, 0)?;
    let after = call(&pool, &launch, diagnostic(root, &entry, b"ignore-exit")?).await?;
    assert_eq!(after[0]["items"][0]["message"], "ignore-exit");
    let mut completion = pool.worker(launch, Start::Authorized)?.finished;
    drop(pool);
    if completion.borrow().is_none() {
        tokio::time::timeout(Duration::from_secs(6), completion.changed()).await??;
    }
    assert!(completion.borrow().is_some());
    assert_eq!(
        std::fs::read_to_string(root.join("exits"))?.lines().count(),
        2
    );
    assert_absent(root, 1)?;
    Ok(())
}

fn assert_absent(root: &Path, row: usize) -> Result<(), Box<dyn Error>> {
    let started = std::fs::read_to_string(root.join("starts"))?;
    let event: Value = serde_json::from_str(started.lines().nth(row).ok_or("missing spawn")?)?;
    let pid = event["pid"].as_u64().ok_or("missing PID")?;
    #[cfg(target_os = "linux")]
    assert!(
        !Path::new("/proc").join(pid.to_string()).exists(),
        "daemon {pid} was not reaped"
    );
    #[cfg(not(target_os = "linux"))]
    let _pid = pid;
    Ok(())
}

#[tokio::test]
async fn rust_analyzer_document_symbols_when_installed() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let root = &temp.path().canonicalize()?;
    // The rustup proxy selects its toolchain from the server's working directory.
    let probe = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::new("rust-analyzer")
            .arg("--version")
            .current_dir(root)
            .kill_on_drop(true)
            .output(),
    )
    .await?;
    match probe {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("rust-analyzer executable unavailable");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
        Ok(output) if !output.status.success() => {
            eprintln!(
                "rust-analyzer --version returned {}. {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return Ok(());
        }
        Ok(_) => {}
    }

    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    std::fs::create_dir(root.join("src"))?;
    let path = Path::new("src/lib.rs");
    let text = b"pub fn visible_symbol() {}\n";
    std::fs::write(root.join(path), text)?;
    let entry = config::Entry {
        command: vec!["rust-analyzer".to_owned()],
        initialization: json!({"checkOnSave":false,"cargo":{"buildScripts":{"enable":false}},"procMacro":{"enable":false}}),
        ..Default::default()
    };
    let launch = Launch::resolve(root, root, &[], &entry)?.uncontained();
    let pool = Pool::default();
    let symbols = call(
        &pool,
        &launch,
        protocol::Operation::Navigation {
            document: document(root, path, text, &entry)?,
            method: "textDocument/documentSymbol",
            position: None,
        },
    )
    .await?;
    assert!(symbols.to_string().contains("visible_symbol"), "{symbols}");
    pool.shutdown().await?;
    Ok(())
}

fn hover(
    root: &Path,
    entry: &config::Entry,
    text: &[u8],
) -> Result<protocol::Operation, Box<dyn Error>> {
    let path = Path::new("unit.lsp");
    std::fs::write(root.join(path), text)?;
    Ok(protocol::Operation::Navigation {
        document: document(root, path, text, entry)?,
        method: "textDocument/hover",
        position: Some((0, 0)),
    })
}

#[tokio::test]
async fn drains_idle_progress_and_delivers_complete_reply_before_eof() -> Result<(), Box<dyn Error>>
{
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let entry = fixture(&root)?;
    let launch = Launch::resolve(&root, &root, &[], &entry)?.uncontained();
    let pool = Pool::default();
    let first = call(&pool, &launch, hover(&root, &entry, b"idle-flood")?).await?;
    assert_eq!(first["contents"]["value"], "idle-flood");
    wait_for_server_event(&root).await?;
    let result = call(&pool, &launch, hover(&root, &entry, b"reply-and-eof")?).await?;
    assert_eq!(result["contents"]["value"], "reply-and-eof");
    pool.shutdown().await?;
    assert_eq!(
        std::fs::read_to_string(root.join("starts"))?
            .lines()
            .count(),
        1
    );
    assert_absent(&root, 0)
}

#[tokio::test]
async fn diagnostics_prefer_matching_versions_and_keep_unversioned_repeats(
) -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let entry = fixture(&root)?;
    let launch = Launch::resolve(&root, &root, &[], &entry)?.uncontained();
    let pool = Pool::default();
    for text in [
        "unversioned first",
        "unversioned again",
        "unversioned-close first",
        "unversioned-close error",
        "mixed",
        "stale",
        "register",
    ] {
        let results = call(&pool, &launch, diagnostic(&root, &entry, text.as_bytes())?).await?;
        assert_eq!(results[0]["items"][0]["message"], text, "{results}");
        assert_eq!(results[0]["versioned"], !text.starts_with("unversioned"));
    }
    let path = Path::new("slow.lsp");
    let text = b"mixed-slow";
    std::fs::write(root.join(path), text)?;
    let query = protocol::Operation::Diagnostics(vec![document(&root, path, text, &entry)?]);
    let results = call(&pool, &launch, query).await?;
    assert_eq!(results[0]["items"][0]["message"], "mixed-slow", "{results}");
    assert_eq!(results[0]["versioned"], true);
    pool.shutdown().await?;
    let event: Value = serde_json::from_str(std::fs::read_to_string(root.join("events"))?.trim())?;
    assert_eq!(event["response"]["error"]["code"], -32601);
    assert_eq!(
        std::fs::read_to_string(root.join("starts"))?
            .lines()
            .count(),
        1
    );
    Ok(())
}

async fn wait_for_server_event(root: &Path) -> Result<(), Box<dyn Error>> {
    let events = root.join("events");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !events.try_exists()? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::io::Result::Ok(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn shutdown_cancels_active_and_queued_jobs() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let entry = fixture(&root)?;
    let launch = Launch::resolve(&root, &root, &[], &entry)?.uncontained();
    let pool = Pool::default();
    let worker = pool.worker(launch, Start::Authorized)?;
    let submit = |text| -> Result<_, Box<dyn Error>> {
        let (reply, response) = oneshot::channel();
        worker
            .jobs
            .try_send(Job {
                operation: hover(&root, &entry, text)?,
                deadline: Instant::now() + Duration::from_secs(8),
                reply,
            })
            .map_err(|_| "could not queue fixture job")?;
        Ok(response)
    };
    let active = submit(b"wait-for-cancel")?;
    wait_for_server_event(&root).await?;
    let queued = submit(b"queued")?;
    pool.shutdown().await?;
    for response in [active, queued] {
        assert!(matches!(
            response.await?,
            Err(protocol::RequestError::Cancelled)
        ));
    }
    assert_eq!(
        std::fs::read_to_string(root.join("opens"))?.lines().count(),
        1
    );
    assert_absent(&root, 0)
}

#[tokio::test]
async fn shutdown_reaps_an_initializing_server_at_the_stop_deadline() -> Result<(), Box<dyn Error>>
{
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let mut entry = fixture(&root)?;
    entry
        .environment
        .insert("LSP_STALL_INITIALIZE".into(), "1".into());
    let launch = Launch::resolve(&root, &root, &[], &entry)?.uncontained();
    let pool = Pool::default();
    let mut worker = pool.worker(launch, Start::Authorized)?;
    let (reply, _response) = oneshot::channel();
    worker
        .jobs
        .try_send(Job {
            operation: hover(&root, &entry, b"initializing")?,
            deadline: Instant::now() + Duration::from_secs(8),
            reply,
        })
        .map_err(|_| "could not start fixture job")?;
    wait_for_server_event(&root).await?;
    tokio::time::timeout(Duration::from_secs(5), pool.shutdown()).await??;
    assert!(matches!(
        worker.outcome().await,
        ProcessError::Daemon(error) if matches!(&*error, ProcessError::Helper(HelperError::Exchange(SessionError::ShutdownDeadline)))
    ));
    assert_absent(&root, 0)
}

/// Nobody is asked after an edit: an unapproved request never starts a
/// server, and reaches one only once an authorized call has started it.
#[tokio::test]
async fn unauthorized_requests_reuse_but_never_start_a_server() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let entry = fixture(&root)?;
    let launch = Launch::resolve(&root, &root, &[], &entry)?.uncontained();
    let pool = Pool::default();
    let (_source, cancellation) = ToolCancellation::channel();
    let unapproved = |text: &'static [u8]| -> Result<_, Box<dyn Error>> {
        Ok(pool.request(
            launch.clone(),
            diagnostic(&root, &entry, text)?,
            Instant::now() + Duration::from_secs(8),
            &cancellation,
            Start::RunningOnly,
        ))
    };
    let refused = unapproved(b"unapproved")?.await;
    assert!(
        matches!(refused, Err(ProcessError::LaunchNotAuthorized)),
        "{refused:?}"
    );
    assert!(!root.join("starts").try_exists()?, "a server started");
    call(&pool, &launch, diagnostic(&root, &entry, b"approved")?).await?;
    let reused = unapproved(b"reused")?.await?;
    assert_eq!(reused[0]["items"][0]["message"], "reused");
    pool.shutdown().await?;
    assert_eq!(
        std::fs::read_to_string(root.join("starts"))?
            .lines()
            .count(),
        1
    );
    Ok(())
}

/// Isolation is on unless the user turns it off, so a server's approval
/// names its sandboxed authority; where no backend exists, it refuses.
#[test]
fn default_configuration_contains_the_server() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let entry = fixture(&root)?;
    let resolved = Launch::resolve(&root, &root, &[], &entry);
    #[cfg(any(target_os = "linux", windows))]
    {
        let launch = resolved?;
        assert!(launch.sandbox.is_some());
        let uncontained = launch.clone().uncontained();
        assert_ne!(
            launch.capability(Vec::new()),
            uncontained.capability(Vec::new())
        );
        assert!(launch != uncontained);
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    assert!(matches!(
        resolved,
        Err(ProcessError::Containment(ContainmentError::Unsupported))
    ));
    Ok(())
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn lsp_sandbox_plan_always_disables_network_even_when_user_enables_shell_network(
) -> Result<(), Box<dyn std::error::Error>> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = loop {
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("grapt-lsp-net-{}-{seq}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => break dir,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let service = root.join("service");
        let work = root.join("work");
        std::fs::create_dir(&service)?;
        std::fs::create_dir(&work)?;
        std::fs::write(
            service.join("grapt.json"),
            br#"{"sandbox":{"enabled":true,"network":true}}"#,
        )?;
        let plan = sandboxed::plan(&work, &service)?.ok_or("expected active LSP sandbox plan")?;
        assert!(
            !plan.network_enabled(),
            "LSP sandbox inherited unrestricted shell network egress"
        );
        assert!(plan.egress().destinations().is_empty());
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&root);
    result
}

#[cfg(unix)]
#[tokio::test]
async fn refused_execs_release_daemon_slots_and_same_launch_can_recover(
) -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let entry = fixture(&root)?;
    let mut launch = Launch::resolve(&root, &root, &[], &entry)?.uncontained();
    let pool = Pool::default();
    for index in 0..MAX_SERVERS {
        launch.program = root.join(format!("server-{index}"));
        std::fs::write(&launch.program, "#!/bin/sh\nexec python3 \"$@\"\n")?;
        let failure = call(&pool, &launch, diagnostic(&root, &entry, b"refused")?).await;
        assert!(
            matches!(failure, Err(ProcessError::Daemon(_))),
            "{failure:?}"
        );
    }
    std::fs::set_permissions(&launch.program, std::fs::Permissions::from_mode(0o700))?;
    let result = call(&pool, &launch, diagnostic(&root, &entry, b"repaired")?).await?;
    assert_eq!(result[0]["items"][0]["message"], "repaired");
    pool.shutdown().await?;
    Ok(())
}
