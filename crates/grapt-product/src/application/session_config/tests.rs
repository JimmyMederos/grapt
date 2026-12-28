use super::*;
use crate::application::ServerApplication;
use crate::production::tests::projection_target;
use crate::tmp_guard::Dir;
use grapt_types::{ClockAuthority, InstructionKey, ProjectId};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{atomic::Ordering, Arc},
};
#[path = "ingress.rs"]
pub(crate) mod ingress;
#[path = "../sandbox_worktree_api_tests.rs"]
mod sandbox_worktree_api_tests;
#[path = "../session_mcp_tests.rs"]
mod session_mcp_tests;
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Root {
    path: Dir,
    _isolated: grapt_extensions::test_isolation::IsolatedServiceGuard,
}
impl Root {
    fn new() -> TestResult<Self> {
        let path = Dir::new("session-config")?;
        for name in ["service", "project", "private", "home", "config", "repos"] {
            std::fs::create_dir_all(path.join(name))?;
        }
        let isolated = grapt_extensions::test_isolation::register(&path.join("service"), &path);
        Ok(Self {
            path,
            _isolated: isolated,
        })
    }
    fn config(&self, file: &str, session: &SessionId, agent: &str) -> TestResult<PathBuf> {
        let path = self.path.join(file);
        std::fs::create_dir_all(path.parent().ok_or("parent")?)?;
        grapt_login::profile_security::protect_directory(path.parent().ok_or("parent")?)?;
        let temporary = path.with_extension("tmp");
        std::fs::write(
            &temporary,
            serde_json::to_vec(&json!({"mcp":{"stateengine":{
            "type":"local", "enabled":false, "command":["node","server.mjs"], "environment":{
                "STATEENGINE_PROJECT_ID":"fixture", "STATEENGINE_AGENT_ID":agent,
                "SECODE_SESSION_ID":session.as_str()}}}}))?,
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
        }
        let opened = std::fs::File::open(&temporary)?;
        grapt_login::profile_security::protect_new_private_file(&temporary, &opened)?;
        drop(opened);
        std::fs::rename(temporary, &path)?;
        Ok(path)
    }
    fn open(&self) -> TestResult<(Arc<ServerApplication>, crate::prompt_driver::PromptDriver)> {
        Ok(crate::application::test_provider::open(
            &self.path.join("service"),
            grapt_store::EventStore::open(&self.path.join("service/events.db"), "session-config")?,
            &projection_target()?,
            crate::application::event_hub()?,
            crate::plugin_runtime::PluginRuntime::empty(),
        )?)
    }
}

fn session(root: &Root, app: &Arc<ServerApplication>, agent: &str) -> TestResult<SessionId> {
    with_identity(
        root,
        app,
        json!({"scope":"project","project_id":"fixture","agent_id":agent}),
    )
}

fn with_identity(
    root: &Root,
    app: &Arc<ServerApplication>,
    identity: Value,
) -> TestResult<SessionId> {
    let seed = grapt_session::SessionSeed::new(
        ProjectId::new("prj_config").ok_or("project")?,
        root.path.join("project").to_str().ok_or("path")?,
        "config witness",
    )?;
    let session = app.create_session_record(&seed)?;
    let (owner, key) = (
        session.clone(),
        InstructionKey::new("stateengine-identity").ok_or("key")?,
    );
    let entry = identity.to_string();
    let created_ms = app.clock.now().as_millis();
    app.on_writer(move |inbox| {
        InstructionService::put_entry(inbox.store_mut(), &owner, &key, &entry, created_ms)
    })??;
    Ok(session)
}

/// `session`'s durable config binding, read on the writer.
fn binding(app: &ServerApplication, session: &SessionId) -> TestResult<Option<Selection>> {
    let session = session.clone();
    Ok(app.on_writer(move |inbox| config_binding::read(inbox.store().connection(), &session))??)
}

async fn bind(
    app: &Arc<ServerApplication>,
    session: &SessionId,
    path: &Path,
    success: bool,
) -> TestResult {
    let body = json!({"capability":"fixture-private", "configPath":path.to_str().ok_or("path")?})
        .to_string();
    let response = ingress::call(
        app,
        "PUT",
        &format!("/api/session/{session}/stateengine/capability"),
        &body,
    )
    .await?;
    assert!(
        response.starts_with(if success {
            b"HTTP/1.1 204"
        } else {
            b"HTTP/1.1 400"
        }),
        "wrong authenticated bind status: {}",
        String::from_utf8_lossy(&response)
    );
    Ok(())
}

/// `session`'s catalog sources for the fixture's service and project.
fn project_sources(
    app: &ServerApplication,
    root: &Root,
    session: &SessionId,
) -> Result<CatalogSources, String> {
    sources(
        &app.inbox_gateway(),
        session,
        &root.path.join("service"),
        &root.path.join("project"),
    )
    .map_err(String::from)
}

/// `session`'s declaration namespace for the fixture's project directory.
fn project_key(app: &ServerApplication, root: &Root, session: &SessionId) -> TestResult<String> {
    Ok(registry_key(
        &app.mcp,
        &app.inbox_gateway(),
        session,
        root.path.join("project").to_str().ok_or("path")?,
    )?)
}

/// A mismatched selected file cannot revoke or replace the old binding.
async fn assert_failed_binds_keep_custody(
    root: &Root,
    app: &Arc<ServerApplication>,
    alice: &SessionId,
    bob: &SessionId,
    prior: &Selection,
) -> TestResult {
    let wrong = root.config("private/wrong.json", bob, "alice")?;
    let prior_capability = app
        .permissions
        .capabilities
        .lock()
        .map_err(|_| "custody")?
        .values
        .get(alice)
        .cloned()
        .ok_or("prior capability")?;
    bind(app, alice, &wrong, false).await?;
    let wrong_agent = root.config("private/wrong-agent.json", alice, "bob")?;
    bind(app, alice, &wrong_agent, false).await?;
    let wrong_project = root.config("private/wrong-project.json", alice, "alice")?;
    let mut wrong_project_json: Value = serde_json::from_slice(&std::fs::read(&wrong_project)?)?;
    wrong_project_json["mcp"]["stateengine"]["environment"]["STATEENGINE_PROJECT_ID"] =
        json!("foreign");
    std::fs::write(&wrong_project, serde_json::to_vec(&wrong_project_json)?)?;
    bind(app, alice, &wrong_project, false).await?;
    assert!(
        Arc::ptr_eq(
            &prior_capability,
            app.permissions
                .capabilities
                .lock()
                .map_err(|_| "custody")?
                .values
                .get(alice)
                .ok_or("retained capability")?
        ),
        "failed config bind revoked private custody"
    );
    assert_eq!(binding(app, alice)?, Some(prior.clone()));
    Ok(())
}

/// A rebind is audited and moves the session to a new declaration namespace
/// that the old route cannot use. Returns the replacement binding and file.
async fn rebind_to_new_namespace(
    root: &Root,
    app: &Arc<ServerApplication>,
    alice: &SessionId,
    prior: &Selection,
) -> TestResult<(Selection, PathBuf)> {
    let prior_registry_key = project_key(app, root, alice)?;
    let replacement = root.config("private/replacement.json", alice, "alice")?;
    bind(app, alice, &replacement, true).await?;
    let replaced = binding(app, alice)?.ok_or("replacement")?;
    assert!(replaced.sequence > prior.sequence, "rebind was not audited");
    assert_ne!(
        prior_registry_key,
        project_key(app, root, alice)?,
        "rebound transport shares an old declaration namespace"
    );
    let (owner, key) = (alice.clone(), prior_registry_key.clone());
    assert!(
        app.on_writer(move |inbox| validate_registry_key_on(inbox, &owner, &key))?
            .is_err(),
        "old route received replacement capability custody"
    );
    let current_key = project_key(app, root, alice)?;
    let owner = alice.clone();
    app.on_writer(move |inbox| validate_registry_key_on(inbox, &owner, &current_key))??;
    Ok((replaced, replacement))
}

/// Asynchronous work bound to the old sequence never publishes; work bound to
/// the current one does.
async fn assert_only_current_binding_publishes(
    app: &ServerApplication,
    alice: &SessionId,
    prior: &Selection,
    replaced: &Selection,
) -> TestResult {
    let stale_published = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stale = Arc::clone(&stale_published);
    assert!(publish_current(
        &app.inbox_gateway(),
        alice,
        Revision::Bound(prior.sequence),
        move || { stale.store(true, Ordering::SeqCst) }
    )
    .await
    .is_err());
    assert!(
        !stale_published.load(Ordering::SeqCst),
        "stale asynchronous work published the old config"
    );
    let current_published = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let current = Arc::clone(&current_published);
    publish_current(
        &app.inbox_gateway(),
        alice,
        Revision::Bound(replaced.sequence),
        move || current.store(true, Ordering::SeqCst),
    )
    .await?;
    assert!(current_published.load(Ordering::SeqCst));
    Ok(())
}

#[tokio::test]
async fn authenticated_config_binding_survives_restart_without_cross_seat_inheritance() -> TestResult
{
    let root = Root::new()?;
    let (app, driver) = root.open()?;
    let alice = session(&root, &app, "alice")?;
    let bob = session(&root, &app, "bob")?;
    let path = root.config("private/alice.json", &alice, "alice")?;
    bind(&app, &alice, &path, true).await?;
    let prior = binding(&app, &alice)?.ok_or("binding")?;
    let published = project_sources(&app, &root, &alice)?;
    assert_eq!(
        published.documents.last().ok_or("document")?.source,
        path.to_string_lossy()
    );
    let bob_sources = project_sources(&app, &root, &bob)?;
    assert!(!bob_sources.document_paths.contains(&path));
    assert_ne!(
        project_key(&app, &root, &alice)?,
        project_key(&app, &root, &bob)?
    );
    assert_failed_binds_keep_custody(&root, &app, &alice, &bob, &prior).await?;
    let (replaced, replacement) = rebind_to_new_namespace(&root, &app, &alice, &prior).await?;
    assert_only_current_binding_publishes(&app, &alice, &prior, &replaced).await?;
    drop(driver);
    drop(app);
    let (app, _driver) = root.open()?;
    assert_eq!(binding(&app, &alice)?, Some(replaced));
    assert!(binding(&app, &bob)?.is_none());
    assert_eq!(
        project_sources(&app, &root, &alice)?
            .documents
            .last()
            .ok_or("reopened document")?
            .source,
        replacement.to_string_lossy()
    );
    // An atomic replacement is reread, and invalid content never falls back.
    root.config("private/replacement.json", &bob, "bob")?;
    assert!(
        project_sources(&app, &root, &alice).is_err(),
        "mismatched atomically replaced configuration fell back"
    );
    Ok(())
}

#[tokio::test]
async fn configured_bad_paths_and_file_protection_refuse_before_binding() -> TestResult {
    let root = Root::new()?;
    let (app, _driver) = root.open()?;
    let alice = session(&root, &app, "alice")?;
    for name in ["project/repository.json", "private/.grapt/config.json"] {
        let path = root.config(name, &alice, "alice")?;
        bind(&app, &alice, &path, false).await?;
    }
    let other_repository = root.config("private/other-repository/config.json", &alice, "alice")?;
    std::fs::write(
        root.path.join("private/other-repository/.git"),
        b"gitdir: /unused",
    )?;
    bind(&app, &alice, &other_repository, false).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = root.config("private/loose.json", &alice, "alice")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        bind(&app, &alice, &path, false).await?;
    }
    #[cfg(unix)]
    {
        let name = format!(
            "private/{}config.json",
            "x/".repeat(grapt_extensions::MAX_ANCESTORS)
        );
        let deep = root.config(&name, &alice, "alice")?;
        bind(&app, &alice, &deep, false).await?;
    }
    bind(&app, &alice, Path::new("relative.json"), false).await?;
    bind(&app, &alice, &root.path.join("private/absent.json"), false).await?;
    assert!(binding(&app, &alice)?.is_none());
    Ok(())
}

#[tokio::test]
async fn mcp_inspection_uses_the_selected_session_and_refuses_stale_or_mismatched_configuration(
) -> TestResult {
    let root = Root::new()?;
    let (app, _driver) = root.open()?;
    let alice = session(&root, &app, "alice")?;
    let bob = session(&root, &app, "bob")?;
    let path = root.config("private/alice.json", &alice, "alice")?;
    bind(&app, &alice, &path, true).await?;
    for (session, visible) in [(&alice, true), (&bob, false)] {
        for route in ["/api/mcp", "/api/mcp/inspect"] {
            let response =
                ingress::call(&app, "GET", &format!("{route}?session={session}"), "").await?;
            let response = String::from_utf8(response)?;
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert_eq!(
                response.contains("stateengine"),
                visible,
                "cross-Session catalog: {response}"
            );
        }
    }
    // The Session's own folder is accepted however this platform spells it.
    let folder = root.path.join("project").to_string_lossy().into_owned();
    let folder = if cfg!(windows) {
        folder.replace('/', "\\").to_uppercase()
    } else {
        folder
    };
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("session", alice.as_str())
        .append_pair("location[directory]", &folder)
        .finish();
    let response = ingress::call(&app, "GET", &format!("/api/mcp/inspect?{query}"), "").await?;
    assert!(response.starts_with(b"HTTP/1.1 200"), "{folder}");
    for query in [
        format!("session={alice}&location[directory]=/different"),
        "session=ses_missing".to_owned(),
        "session=not-a-session".to_owned(),
        format!("session={alice}&session={bob}"),
    ] {
        let response = ingress::call(&app, "GET", &format!("/api/mcp/inspect?{query}"), "").await?;
        assert!(
            response.starts_with(b"HTTP/1.1 400"),
            "invalid selector was accepted"
        );
    }
    let query = serde_json::from_value(json!({"session":alice.as_str()}))?;
    let stale = crate::application::session_catalog::select(&app, &query).await?;
    let replacement = root.config("private/replacement.json", &alice, "alice")?;
    bind(&app, &alice, &replacement, true).await?;
    assert!(
        stale.validate_current(&app).await.is_err(),
        "old MCP inspection survived rebind"
    );
    root.config("private/replacement.json", &bob, "bob")?;
    let response = ingress::call(
        &app,
        "GET",
        &format!("/api/mcp/inspect?session={alice}"),
        "",
    )
    .await?;
    assert!(
        response.starts_with(b"HTTP/1.1 400"),
        "invalid bound file fell back to service config"
    );
    Ok(())
}

/// A server added for one Session is listed for that Session alone, and leaves
/// with its last window. Disabled, so the listing is all that is under test.
#[tokio::test]
async fn a_server_added_for_a_session_is_its_own_until_its_last_window_leaves() -> TestResult {
    async fn listed(app: &Arc<ServerApplication>, query: &str) -> TestResult<bool> {
        let response = ingress::call(app, "GET", &format!("/api/mcp?{query}"), "").await?;
        let response = String::from_utf8(response)?;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        Ok(response.contains("bridge"))
    }
    let root = Root::new()?;
    let (app, _driver) = root.open()?;
    let (alice, bob) = (session(&root, &app, "alice")?, session(&root, &app, "bob")?);
    let (hers, his) = (format!("session={alice}"), format!("session={bob}"));
    let folder = url::form_urlencoded::Serializer::new(String::new())
        .append_pair(
            "location[directory]",
            &root.path.join("project").to_string_lossy(),
        )
        .finish();
    let server = json!({"config":{"type":"local","command":["unused"],"disabled":true}});
    let route = format!("/api/mcp/bridge?{hers}");
    let added = ingress::call(&app, "PUT", &route, &server.to_string()).await?;
    assert!(added.starts_with(b"HTTP/1.1 204"));
    assert!(listed(&app, &hers).await?);
    assert!(!listed(&app, &his).await?, "another Session sees it");
    assert!(!listed(&app, &folder).await?, "the folder sees it");
    let returned = app.hub.windows().attach(&alice).ok_or("window")?;
    app.close_after_last_window(&alice).await;
    assert!(listed(&app, &hers).await?, "a returned window lost it");
    drop(returned);
    app.close_after_last_window(&alice).await;
    assert!(!listed(&app, &hers).await?, "it outlived its client");
    Ok(())
}

/// Poll `owner`'s forms until its server's startup form appears, then answer
/// it. Nobody else in the folder, listed as `query`, sees it or can answer.
async fn answer_startup_form(
    app: &Arc<ServerApplication>,
    query: &str,
    (owner, other): (&SessionId, &SessionId),
) -> TestResult {
    async fn listed(app: &Arc<ServerApplication>, route: &str) -> TestResult<Vec<Value>> {
        let response = String::from_utf8(ingress::call(app, "GET", route, "").await?)?;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let (_, body) = response.split_once("\r\n\r\n").ok_or("HTTP head")?;
        let mut body: Value = serde_json::from_str(body)?;
        Ok(serde_json::from_value(body["data"].take())?)
    }
    let answer = json!({"answer":{"name":"Alice"}}).to_string();
    for _ in 0..100 {
        let forms = listed(app, &format!("/api/session/{owner}/form")).await?;
        if let Some(form) = forms.first() {
            assert_eq!(form["metadata"]["message"], "Alice startup");
            assert_eq!(form["metadata"]["startup"], true);
            assert_eq!(form["sessionID"], owner.as_str());
            let id = form["id"].as_str().ok_or("form id")?;
            let folder = listed(app, &format!("/api/form/request?{query}")).await?;
            assert!(folder.is_empty(), "the folder sees it: {folder:?}");
            let theirs = listed(app, &format!("/api/session/{other}/form")).await?;
            assert!(theirs.is_empty(), "another Session sees it: {theirs:?}");
            for stranger in [
                format!("/api/session/global/form/{id}/reply?{query}"),
                format!("/api/session/{other}/form/{id}/reply"),
            ] {
                let refused = ingress::call(app, "POST", &stranger, &answer).await?;
                assert!(refused.starts_with(b"HTTP/1.1 404"), "{stranger}");
            }
            let route = format!("/api/session/{owner}/form/{id}/reply");
            let reply = ingress::call(app, "POST", &route, &answer).await?;
            assert!(
                reply.starts_with(b"HTTP/1.1 204"),
                "{}",
                String::from_utf8_lossy(&reply)
            );
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    Err("startup form was not available to its Session".into())
}

/// `owner` sees only its own prompt and resource, both at `cwd`.
async fn assert_owner_catalog(
    app: &Arc<ServerApplication>,
    owner: &SessionId,
    commands: &grapt_api::wire::CommandInspectionResponseDto,
    label: &str,
    cwd: &str,
) -> TestResult {
    let prompts: Vec<_> = commands
        .data()
        .get()
        .as_slice()
        .iter()
        .filter_map(|row| row.mcp().as_present())
        .map(|binding| binding.name().get().as_str())
        .collect();
    assert_eq!(prompts, [format!("{label}_prompt")]);
    assert_eq!(commands.location().get().directory().get().as_str(), cwd);
    let resources: grapt_api::wire::McpResourcesResponseDto = ingress::page(
        &ingress::call(
            app,
            "GET",
            &format!("/api/mcp/resource?session={owner}"),
            "",
        )
        .await?,
    )?;
    let names: Vec<_> = resources
        .data()
        .get()
        .resources()
        .get()
        .as_slice()
        .iter()
        .map(|row| row.name().get().as_str())
        .collect();
    assert_eq!(names, [format!("{label}_resource")]);
    assert_eq!(resources.location().get().directory().get().as_str(), cwd);
    Ok(())
}

/// The scopes of the catalog-change notifications a cancelled subscription
/// still holds.
fn catalog_refresh_scopes(
    refresh: &grapt_api::DogfoodEventSubscription,
) -> TestResult<Vec<String>> {
    let mut scopes = Vec::new();
    for _ in 0..16 {
        let Some(frame) = refresh.next_frame()? else {
            break;
        };
        let text = std::str::from_utf8(&frame)?;
        let data = text
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            .ok_or("SSE data")?;
        let event: Value = serde_json::from_str(data.trim())?;
        if event["type"] == "mcp.catalog.changed" {
            scopes.push(
                event["data"]["scope"]
                    .as_str()
                    .ok_or("refresh scope")?
                    .to_owned(),
            );
        }
    }
    Ok(scopes)
}

#[tokio::test]
async fn scoped_content_keeps_startup_directory_and_refresh_namespace_distinct() -> TestResult {
    use grapt_api::wire::{
        CommandInspectionResponseDto, McpContentRequestDto, McpContentResponseDto,
    };
    let root = Root::new()?;
    let (app, _driver) = root.open()?;
    let alice = session(&root, &app, "alice")?;
    let bob = session(&root, &app, "bob")?;
    let mut alice_peer = ingress::content_peer("alice", true).await?;
    let bob_peer = ingress::content_peer("bob", false).await?;
    for (owner, label, peer) in [(&alice, "alice", &alice_peer), (&bob, "bob", &bob_peer)] {
        let path = root.config(&format!("private/{label}.json"), owner, label)?;
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        config["mcp"]["content-server"] = json!({"type":"remote","url":peer.url,"enabled":true});
        std::fs::write(&path, serde_json::to_vec(&config)?)?;
        bind(&app, owner, &path, true).await?;
    }
    let directory = root.path.join("project");
    let location = grapt_types::LocationRef::new(directory.to_str().ok_or("cwd")?, None)?;
    let cwd = location.directory();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("location[directory]", cwd)
        .finish();
    let (host, recipient) = ingress::approver(&app, &format!("session={alice}")).await?;
    let discover_path = format!("/api/command/inspect?session={alice}");
    let (discovered, answered) = tokio::join!(
        ingress::call(&app, "GET", &discover_path, ""),
        answer_startup_form(&app, &query, (&alice, &bob))
    );
    answered?;
    let alice_commands: CommandInspectionResponseDto = ingress::page(&discovered?)?;
    let bob_commands: CommandInspectionResponseDto = ingress::page(
        &ingress::call(
            &app,
            "GET",
            &format!("/api/command/inspect?session={bob}"),
            "",
        )
        .await?,
    )?;
    for (owner, commands, label) in [
        (&alice, &alice_commands, "alice"),
        (&bob, &bob_commands, "bob"),
    ] {
        assert_owner_catalog(&app, owner, commands, label, cwd).await?;
    }
    let cwd_commands: CommandInspectionResponseDto = ingress::page(
        &ingress::call(&app, "GET", &format!("/api/command/inspect?{query}"), "").await?,
    )?;
    let scope = |commands: &CommandInspectionResponseDto| {
        commands
            .mcp_scope()
            .as_present()
            .map(|value| value.as_str().to_owned())
            .ok_or("scope")
    };
    let alice_scope = scope(&alice_commands)?;
    assert_ne!(alice_scope, scope(&bob_commands)?);
    assert_ne!(alice_scope, scope(&cwd_commands)?);
    // Initial connection hints cannot satisfy the notification assertion.
    let refresh = app.hub.subscribe_host()?;
    let request: McpContentRequestDto =
        serde_json::from_value(json!({"action":"read_resource","uri":"fixture://content"}))?;
    let content: McpContentResponseDto = ingress::page(
        &ingress::call(
            &app,
            "POST",
            &format!("/api/mcp/content-server/content?session={alice}"),
            &serde_json::to_string(&request)?,
        )
        .await?,
    )?;
    let McpContentResponseDto::UserContent { location, content } = content else {
        return Err("resource read did not return user content".into());
    };
    assert_eq!(location.directory().get().as_str(), cwd);
    assert!(content.text.as_str().contains("alice private content"));
    assert!(!content.text.as_str().contains("bob private content"));
    refresh.cancel();
    assert_eq!(catalog_refresh_scopes(&refresh)?, [alice_scope]);
    alice_peer.finish().await?;
    drop(recipient);
    assert!(matches!(
        host.stop().await,
        grapt_api::ApiHostExit::StoppedGracefully { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn stateengine_identity_without_binding_excludes_the_owner_catalog() -> TestResult {
    let root = Root::new()?;
    let (app, _driver) = root.open()?;
    let mut registry = grapt_extensions::mcp::registry(Arc::new(grapt_store::SystemClock))?;
    registry.stateengine_resolver = Some(|| std::env::current_exe().ok());
    let directory = root.path.join("project");
    let location = directory.to_str().ok_or("directory")?;
    let folder = grapt_extensions::mcp::folder_key(location);
    for id in [
        session(&root, &app, "agent")?,
        with_identity(&root, &app, json!({"scope":"incognito"}))?,
    ] {
        assert!(binding(&app, &id)?.is_none());
        let revision = revision_via_writer(&app.inbox_gateway(), &id)?;
        let sources = project_sources(&app, &root, &id)?;
        let read = |scope: Revision| {
            crate::connections::McpSnapshot::read_with(
                &sources,
                location,
                scope.resolver(&registry),
            )
        };
        assert!(read(Revision::Folder)?.0.is_bundled("stateengine"));
        assert!(!read(revision)?.0.declared.contains_key("stateengine"));
        let query = serde_json::from_value(json!({"session":id.as_str()}))?;
        let selected = crate::application::session_catalog::select(&app, &query).await?;
        assert_eq!(selected.registry_key, project_key(&app, &root, &id)?);
        assert_ne!(selected.registry_key, folder);
        assert!(
            publish_current(&app.inbox_gateway(), &id, Revision::Folder, || {})
                .await
                .is_err()
        );
    }
    Ok(())
}
