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
    registry.end_runtime_servers(&alice, || true).await;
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
    registry.end_runtime_servers(&session, || true).await;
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

type Set<'a> = &'a [(&'a str, &'a str)];

/// Make `servers`, each a name and an instance, exactly what `session` has.
async fn replace(
    registry: &McpRegistry,
    session: &SessionId,
    servers: Set<'_>,
) -> Result<(), RegistryEditError> {
    let edit = registry.begin_edit(session);
    let named = |(name, instance): &(&str, &str)| (name.to_string(), healthy_local(instance));
    let change = RuntimeChange::Replace(servers.iter().map(named).collect());
    let key = session_key(session, None, FOLDER);
    registry.change_runtime(&key, Some(&edit), change).await
}

#[tokio::test]
async fn replacing_a_sessions_servers_restarts_only_what_changed() -> TestResult {
    let registry = registry_for_tests();
    let session: SessionId = "ses_attach".parse()?;
    replace(&registry, &session, &[("kept", "k"), ("renamed", "r")]).await?;
    let first = seen(&registry, &session, FOLDER).await;
    let key = registry.session_location(&session, None, FOLDER);
    let handle = |name: &'static str| registry.io_handle_for_test(&key, name);
    let (kept, renamed) = (handle("kept").await, handle("renamed").await);
    let (kept, renamed) = (kept.ok_or("kept")?, renamed.ok_or("renamed")?);
    replace(&registry, &session, &[("kept", "k"), ("other", "r")]).await?;
    assert!(renamed.is_retired() && !kept.is_retired());
    let second = seen(&registry, &session, FOLDER).await;
    assert_eq!(second.keys().collect::<Vec<_>>(), ["kept", "other", "repo"]);
    for name in ["kept", "repo"] {
        assert_eq!(second[name], first[name], "{name} was restarted");
    }
    // A set the bound refuses changes nothing.
    let many = (0..=MAX_RUNTIME_SERVERS).map(|n| (n.to_string(), healthy_local("x")));
    let edit = registry.begin_edit(&session);
    let change = RuntimeChange::Replace(many.collect());
    let refused = registry.change_runtime(&key, Some(&edit), change).await;
    assert!(matches!(refused, Err(RegistryEditError::RuntimeCapacity)));
    assert_eq!(seen(&registry, &session, FOLDER).await, second);

    // With none left it is an ordinary Session of its folder again.
    replace(&registry, &session, &[]).await?;
    assert!(kept.is_retired());
    assert!(!registry.retains_location(&key).await);
    let folder = seen(&registry, &session, FOLDER).await;
    assert_eq!(folder.keys().collect::<Vec<_>>(), ["repo"]);
    Ok(())
}

/// The last window's grace and a deletion each race with a client changing the
/// Session's servers; neither may end what came after it nor leak what did not.
#[tokio::test]
async fn ending_a_session_and_changing_its_servers_never_leak_or_lose_one() -> TestResult {
    let registry = Arc::new(registry_for_tests());
    let session: SessionId = "ses_ending".parse()?;
    let named = registry.session_location(&session, None, FOLDER);
    replace(&registry, &session, &[("bridge", "b")]).await?;
    let own = registry.session_location(&session, None, FOLDER);
    assert_ne!(own, named);
    registry.end_runtime_servers(&session, || false).await;
    assert_eq!(registry.session_location(&session, None, FOLDER), own);

    // Begun before the deletion, committed after it.
    let edit = registry.begin_edit(&session);
    let (deleting, deleted) = (Arc::clone(&registry), session.clone());
    tokio::task::spawn_blocking(move || deleting.end_session(&deleted)).await?;
    let change = RuntimeChange::Add("late".into(), healthy_local("late"));
    let late = registry.change_runtime(&own, Some(&edit), change).await;
    assert!(matches!(late, Err(RegistryEditError::SessionEnded)));
    assert_eq!(registry.session_location(&session, None, FOLDER), named);
    Ok(())
}

/// What a request registered starts only while its Session still looks there:
/// past that, nothing would ever end the connection.
#[tokio::test]
async fn servers_never_start_for_a_session_that_let_go_of_them() -> TestResult {
    for gone in ["deleted", "unwatched", "rebound"] {
        let registry = Arc::new(registry_for_tests());
        let session: SessionId = "ses_letting_go".parse()?;
        let key = session_key(&session, None, FOLDER);
        let edit = registry.begin_edit(&session);
        let bridge = declared("bridge", healthy_local("b"));
        let change = RuntimeChange::Replace(bridge);
        registry.change_runtime(&key, Some(&edit), change).await?;
        let (roots, none) = (roots::Config::default(), BTreeMap::new());
        let revision = registry.roots_revision()?;
        let start =
            || registry.start_registered(&key, Some(&edit), FOLDER, &roots, &none, revision);
        start().await?;
        assert_eq!(registry.connect_attempts(), 1);
        let (ending, ended) = (Arc::clone(&registry), session.clone());
        match gone {
            "unwatched" => ending.end_runtime_servers(&ended, || true).await,
            "deleted" => tokio::task::spawn_blocking(move || ending.end_session(&ended)).await?,
            _ => {
                let rebind = move || ending.retire_revisions(&ended, Some(4));
                tokio::task::spawn_blocking(rebind).await?;
            }
        }
        // Whether it let go before the start or between its two steps.
        let refused = start().await;
        let moved = Err(roots::RootAuthorityError::SessionMoved);
        assert_eq!(
            format!("{refused:?}"),
            format!("{:?}", moved as Result<(), _>)
        );
        let human_wait = crate::client::HumanWait::default();
        let startup = admission::StartupSelection {
            publication: false,
            directory: FOLDER,
            server: None,
            edit: Some(&edit),
            human_wait: &human_wait,
        };
        let read = |entries: &BTreeMap<String, ServerEntry>, _: &[String]| entries.len();
        let seen =
            admission::with_status_with_wait(&registry, &key, &none, false, None, startup, read);
        assert_eq!(seen.await, 0, "{gone}");
        assert!(!registry.retains_location(&key).await, "{gone}");
        assert_eq!(registry.connect_attempts(), 1, "{gone}");
    }
    Ok(())
}

#[tokio::test]
async fn a_changed_folder_server_is_retired_in_each_session_that_draws_from_it() -> TestResult {
    let registry = registry_for_tests();
    let (drawing, overriding): (SessionId, SessionId) =
        ("ses_drawing".parse()?, "ses_overriding".parse()?);
    let folder = folder_key(FOLDER);
    let add = |instance: &str| ("added".to_owned(), healthy_local(instance));
    let (name, first) = add("first");
    registry.register_runtime(&folder, name, first).await?;
    replace(&registry, &drawing, &[("own", "d")]).await?;
    replace(&registry, &overriding, &[("added", "mine")]).await?;
    for session in [&drawing, &overriding] {
        seen(&registry, session, FOLDER).await;
    }
    let held = |session: &SessionId| {
        let key = session_key(session, None, FOLDER);
        let registry = &registry;
        async move { registry.io_handle_for_test(&key, "added").await }
    };
    let (stale, own) = (held(&drawing).await, held(&overriding).await);
    let (stale, own) = (stale.ok_or("folder copy")?, own.ok_or("override")?);
    let (name, second) = add("second");
    registry.register_runtime(&folder, name, second).await?;
    assert!(stale.is_retired(), "a withdrawn declaration still serves");
    assert!(!own.is_retired(), "an override was restarted");
    Ok(())
}

/// A turn that began before its Session had servers of its own keeps the
/// connections it moves to, and a rebound Session keeps none of its old ones.
#[tokio::test]
async fn a_turn_protects_every_location_of_its_session() -> TestResult {
    let mut registry = registry_for_tests();
    registry.retained_locations = 2;
    let session: SessionId = "ses_turn".parse()?;
    let turn = registry.hold_location(&folder_key(FOLDER), &session).await;
    let turn = turn.ok_or("the turn was refused a location")?;
    replace(&registry, &session, &[("bridge", "b")]).await?;
    seen(&registry, &session, FOLDER).await;
    let own = registry.session_location(&session, None, FOLDER);
    let other = declared("srv", healthy_local("srv"));
    registry.with_status("/projects/next", &other, |_| ()).await;
    assert!(registry.retains_location(&own).await, "evicted mid-turn");
    assert!(!registry.retains_location("/projects/next").await);
    drop(turn);

    let registry = Arc::new(registry);
    let rebound = Arc::clone(&registry);
    let owner = session.clone();
    tokio::task::spawn_blocking(move || rebound.retire_revisions(&owner, Some(4))).await?;
    assert!(!registry.retains_location(&own).await);
    Ok(())
}

/// A released connection may still be finishing: waiting for its slot costs one
/// idle location, and a server that connects nothing costs none.
#[tokio::test]
async fn a_new_connection_releases_at_most_one_location() -> TestResult {
    use std::sync::atomic::Ordering;
    let registry = registry_for_tests();
    let server = declared("srv", healthy_local("srv"));
    for idle in ["/projects/oldest", "/projects/older"] {
        registry.with_status(idle, &server, |_| ()).await;
    }
    let count = registry.connections_for_test();
    let before = count.swap(MAX_LIVE_CONNECTIONS + 1, Ordering::SeqCst);
    assert_eq!(before, 2);
    let disabled = declared("srv", Declaration::Disabled);
    registry
        .with_status("/projects/off", &disabled, |_| ())
        .await;
    assert!(registry.retains_location("/projects/oldest").await);

    let next = registry.with_status("/projects/next", &server, |entries| {
        entries["srv"].status_label()
    });
    let finishing = async {
        while registry.retains_location("/projects/oldest").await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        count.fetch_sub(1, Ordering::SeqCst);
    };
    let (label, ()) = tokio::join!(next, finishing);
    assert_eq!(label, "connected");
    assert!(registry.retains_location("/projects/older").await);
    Ok(())
}
