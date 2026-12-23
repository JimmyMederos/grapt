//! A server registered for one Session is that Session's alone.
use super::super::*;
use super::fixtures::*;
use grapt_types::SessionId;
use serde_json::json;
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FOLDER: &str = r"\\Host\Share\Proj";
const RESPELLED: &str = r"\\host/share/proj";

/// Each server `session` sees in `directory`, with what was launched for it.
async fn seen(
    registry: &McpRegistry,
    session: &SessionId,
    directory: &str,
) -> BTreeMap<String, LaunchIdentity> {
    let key = registry.session_location(session, None, directory);
    let configured = declared("repo", healthy_local("repo"));
    registry
        .with_status_at(&key, directory, &configured, |entries| {
            let launched = |(name, entry): (&String, _)| (name.clone(), live_launch(entry));
            entries.iter().map(launched).collect()
        })
        .await
}

#[tokio::test]
async fn sessions_in_one_folder_never_share_a_runtime_server() -> TestResult {
    let registry = registry_for_tests();
    let (alice, bob): (SessionId, SessionId) = ("ses_alice".parse()?, "ses_bob".parse()?);
    let plain: SessionId = "ses_plain".parse()?;
    assert_eq!(folder_key(FOLDER), folder_key(RESPELLED));
    for revision in [None, Some(7)] {
        assert_eq!(
            session_key(&alice, revision, FOLDER),
            session_key(&alice, revision, RESPELLED)
        );
    }
    for (session, instance) in [(&alice, "alice"), (&bob, "bob")] {
        registry
            .register_runtime(
                &session_key(session, None, FOLDER),
                "bridge".into(),
                healthy_local(instance),
            )
            .await?;
    }
    let (hers, his) = (
        seen(&registry, &alice, FOLDER).await,
        seen(&registry, &bob, FOLDER).await,
    );
    let others = seen(&registry, &plain, FOLDER).await;
    assert_eq!(hers.keys().collect::<Vec<_>>(), ["bridge", "repo"]);
    assert_eq!(*hers["bridge"].declaration, healthy_local("alice"));
    assert_eq!(*his["bridge"].declaration, healthy_local("bob"));
    assert_eq!(others.keys().collect::<Vec<_>>(), ["repo"]);
    // Another spelling of the folder finds the same connections, unrestarted.
    assert_eq!(seen(&registry, &alice, RESPELLED).await, hers);
    assert_eq!(seen(&registry, &plain, RESPELLED).await, others);

    // Her approved route reaches neither his server nor the shared folder.
    let tool = discovered_tool();
    for session in [&bob, &plain] {
        let location = registry.session_location(session, None, FOLDER);
        let target = CallTarget {
            location: &location,
            server: "bridge",
            tool: &tool,
            approved: &hers["bridge"],
        };
        let refused = registry
            .call(target, "call-other", json!({}), Duration::from_secs(5))
            .await;
        assert!(
            matches!(
                refused,
                Err(McpCallRefusal::ConnectionReplaced { .. } | McpCallRefusal::NoSuchServer(_))
            ),
            "{refused:?}"
        );
    }

    let own = registry.session_location(&alice, None, FOLDER);
    let process = registry.io_handle_for_test(&own, "bridge").await;
    let process = process.ok_or("her server is not live")?;
    registry.end_runtime_servers(&alice).await;
    assert!(process.is_retired(), "her server outlived her Session");
    assert!(!registry.retains_location(&own).await);
    assert_eq!(seen(&registry, &alice, FOLDER).await, others);
    assert_eq!(seen(&registry, &bob, FOLDER).await, his);
    Ok(())
}

/// Bound configuration outlives the client; what the client added does not.
#[tokio::test]
async fn ending_runtime_servers_keeps_a_sessions_bound_configuration() -> TestResult {
    let registry = registry_for_tests();
    let session: SessionId = "ses_bound".parse()?;
    let key = registry.session_location(&session, Some(3), FOLDER);
    registry
        .register_runtime(&key, "bridge".into(), healthy_local("bridge"))
        .await?;
    let bound = declared("bound", healthy_local("bound"));
    let names = |entries: &BTreeMap<String, ServerEntry>| entries.keys().cloned().collect();
    let before: Vec<String> = registry.with_status_at(&key, FOLDER, &bound, names).await;
    assert_eq!(before, ["bound", "bridge"]);
    let attempts = registry.connect_attempts();
    registry.end_runtime_servers(&session).await;
    let after: Vec<String> = registry.with_status_at(&key, FOLDER, &bound, names).await;
    assert_eq!(after, ["bound"]);
    assert_eq!(registry.connect_attempts(), attempts, "it was restarted");
    Ok(())
}

/// Sessions with their own servers fill the process bound sooner, so an idle
/// one gives its connections up instead of leaving the next without any.
#[tokio::test]
async fn a_full_registry_releases_an_idle_location_for_a_new_connection() -> TestResult {
    let registry = registry_for_tests();
    let server = declared("srv", healthy_local("srv"));
    let idle = registry
        .with_status("/projects/idle", &server, |_| ())
        .await;
    let _taken = (1..MAX_LIVE_CONNECTIONS)
        .map(|_| ConnectionSlot::admit(registry.connections_for_test(), MAX_LIVE_CONNECTIONS))
        .collect::<Option<Vec<_>>>()
        .ok_or("the bound was reached early")?;
    let label = registry
        .with_status("/projects/next", &server, |entries| {
            entries["srv"].status_label()
        })
        .await;
    assert_eq!((idle, label), ((), "connected"));
    assert!(!registry.retains_location("/projects/idle").await);
    Ok(())
}
