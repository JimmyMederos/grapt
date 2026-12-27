use super::*;
use crate::tmp_guard::Dir;

#[path = "permission_preview_tests.rs"]
mod preview_tests;

fn application(
    root: &Dir,
    file: bool,
) -> Result<Arc<ServerApplication>, Box<dyn std::error::Error>> {
    let store = if file {
        grapt_store::EventStore::open(&root.0.join("database.sqlite3"), "view-test")?
    } else {
        grapt_store::EventStore::open_in_memory()?
    };
    let (app, _driver) = crate::application::test_provider::open(
        &root.0,
        store,
        &target()?,
        crate::application::event_hub()?,
        crate::plugin_runtime::PluginRuntime::empty(),
    )?;
    Ok(app)
}

fn session(app: &ServerApplication, root: &Dir) -> Result<SessionId, Box<dyn std::error::Error>> {
    let seed = grapt_session::SessionSeed::new(
        ProjectId::new("prj_view").ok_or("project")?,
        root.0.to_str().ok_or("root encoding")?.to_owned(),
        "view",
    )?;
    Ok(app.create_session_record(&seed)?)
}

/// The owner's parts, owned, so writer work can rebuild the borrowed owner.
fn owned(owner: &PermissionOwner<'_>) -> (String, AuthenticatedClientId) {
    (owner.subject.to_owned(), owner.client.clone())
}

fn ask(
    app: &ServerApplication,
    owner: &PermissionOwner<'_>,
    session: &SessionId,
    index: usize,
    metadata: Option<&serde_json::Value>,
) -> Result<PermissionId, Box<dyn std::error::Error>> {
    let id: PermissionId = format!("per_view{index}").parse()?;
    let event: EventId = format!("evt_view{index}").parse()?;
    let agent = AgentId::new("agt_view").ok_or("agent")?;
    let project = ProjectId::new("prj_view").ok_or("project")?;
    let (subject, client) = owned(owner);
    let (created, session, metadata) = (id.clone(), session.clone(), metadata.cloned());
    let effect = on_app_writer(app, move |app, inbox| {
        let owner = PermissionOwner {
            subject: &subject,
            client: &client,
        };
        Ok(app.lock_permissions().create(
            inbox.store_mut(),
            &owner,
            &event,
            &created,
            &session,
            &agent,
            &[],
            &project,
            "read",
            &["file.txt".to_owned()],
            None,
            metadata.as_ref(),
            None,
            100,
        )?)
    })?;
    assert_eq!(effect, PermissionCreateEffect::Ask);
    Ok(id)
}

fn parity(
    app: &ServerApplication,
    owner: &PermissionOwner<'_>,
    session: Option<&SessionId>,
) -> TestResult {
    let accelerated = app
        .permissions
        .view
        .poll(owner, session)
        .ok_or("view unavailable")?
        .map_err(|error| format!("view: {error:?}"))?;
    let durable = {
        let (subject, client) = owned(owner);
        let session = session.cloned();
        on_app_writer(app, move |app, inbox| {
            let owner = PermissionOwner {
                subject: &subject,
                client: &client,
            };
            Ok(app
                .lock_permissions()
                .list(inbox.store(), &owner, session.as_ref())?)
        })?
    };
    assert_eq!(accelerated, durable);
    Ok(())
}

#[test]
fn owner_session_ordering_and_has_more_match_durable_queries() -> TestResult {
    let root = git_root("permission-poll")?;
    let app = application(&root, false)?;
    let session_a = session(&app, &root)?;
    let session_b = session(&app, &root)?;
    let client = AuthenticatedClientId::new("client_view").ok_or("client")?;
    let wrong_client = AuthenticatedClientId::new("client_other").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "subject_view",
        client: &client,
    };
    // One session holds at most the 128 open asks its snapshot carries; the
    // global list still spans sessions and must disclose what it omits.
    for index in 0..131 {
        let target = if index < 128 { &session_a } else { &session_b };
        ask(&app, &owner, target, index, None)?;
    }
    for session in [None, Some(&session_a), Some(&session_b)] {
        parity(&app, &owner, session)?;
    }
    parity(
        &app,
        &PermissionOwner {
            subject: "other",
            client: &client,
        },
        None,
    )?;
    parity(
        &app,
        &PermissionOwner {
            subject: "subject_view",
            client: &wrong_client,
        },
        Some(&session_a),
    )?;
    let page = polling_page(&app, &owner, None).map_err(|error| format!("{error:?}"))?;
    assert_eq!(page.requests.len(), 128);
    assert!(page.has_more);
    assert_eq!(page.requests[0].id.as_str(), "per_view130");
    assert!(
        app.permissions
            .view
            .allocation_bytes()
            .ok_or("generation missing")?
            < 1_048_576
    );
    Ok(())
}

#[test]
fn capacity_fallback_preserves_commit_startup_reads_and_recovers_on_cancel() -> TestResult {
    let root = git_root("permission-poll")?;
    let mut app = application(&root, true)?;
    let session = session(&app, &root)?;
    let client = AuthenticatedClientId::new("client_view").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "subject_view",
        client: &client,
    };
    let metadata = json!({"large":"x".repeat(1_048_576)});
    let id = ask(&app, &owner, &session, 500, Some(&metadata))?;
    assert!(
        app.permissions.view.allocation_bytes().is_none(),
        "over-capacity snapshot stayed available"
    );
    assert_eq!(
        polling_page(&app, &owner, Some(&session))
            .map_err(|error| format!("{error:?}"))?
            .requests[0]
            .metadata,
        Some(metadata)
    );
    app.ensure_session_writer(&session)?;
    {
        let (subject, client) = owned(&owner);
        let (session, id) = (session.clone(), id.clone());
        let event: EventId = "evt_cancel_view".parse()?;
        let cancelled = on_app_writer(&app, move |app, inbox| {
            let owner = PermissionOwner {
                subject: &subject,
                client: &client,
            };
            Ok(app
                .lock_permissions()
                .cancel_tool(inbox.store_mut(), &owner, &session, &id, &event, 101)?
                .is_some())
        })?;
        assert!(cancelled);
    }
    assert!(
        app.permissions.view.allocation_bytes().is_some(),
        "terminal row did not restore available snapshot"
    );
    assert!(polling_page(&app, &owner, Some(&session))
        .map_err(|error| format!("{error:?}"))?
        .requests
        .is_empty());
    // A restart reads the settled store back without resurrecting the ask.
    drop(app);
    app = application(&root, true)?;
    assert!(app.permissions.view.allocation_bytes().is_some());
    assert!(polling_page(&app, &owner, Some(&session))
        .map_err(|error| format!("{error:?}"))?
        .requests
        .is_empty());
    Ok(())
}

#[test]
fn deletion_and_corrupt_lifecycle_keep_existing_session_refusals() -> TestResult {
    let root = git_root("permission-poll")?;
    let app = application(&root, false)?;
    let session = session(&app, &root)?;
    let client = AuthenticatedClientId::new("client_view").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "subject_view",
        client: &client,
    };
    ask(&app, &owner, &session, 700, None)?;
    {
        let session = session.clone();
        on_app_writer(&app, move |app, inbox| {
            let authorities = DeterministicAuthorities::new(&*app.clock, &*app.ids);
            grapt_session::tombstone_session(inbox.store_mut(), &authorities, &session)?;
            Ok(())
        })?;
    }
    assert!(app.get_record(&session).is_err());
    assert!(polling_page(&app, &owner, Some(&session)).is_err());
    parity(&app, &owner, None)?;
    let corrupt_session = self::session(&app, &root)?;
    {
        let corrupt_session = corrupt_session.clone();
        on_app_writer(&app, move |_, inbox| {
            let aggregate = grapt_store::AggregateId::Session(corrupt_session.clone());
            let writer = inbox.store().fencing_token(&aggregate)?;
            let tx = inbox.store_mut().governed_transaction()?;
            // A deliberately corrupt lifecycle fact, with no semantic projector.
            grapt_store::EventStore::append_within(
                &tx,
                grapt_store::AppendInput {
                    id: &"evt_corrupt_view".parse()?,
                    aggregate,
                    writer,
                    kind_name: "session.renamed",
                    version: EventVersion::new(1).ok_or("version")?,
                    created_ms: 102,
                    data: &json!({"sessionID":corrupt_session.as_str()}),
                },
                &mut [],
            )?;
            tx.commit()?.discard();
            Ok(())
        })?;
    }
    assert!(
        app.permissions.view.allocation_bytes().is_none(),
        "corrupt lifecycle was treated as a valid snapshot"
    );
    assert!(app.get_record(&corrupt_session).is_err());
    assert!(polling_page(&app, &owner, Some(&corrupt_session)).is_err());
    Ok(())
}

#[test]
fn legacy_deletion_uses_durable_validation_in_permission_view() -> TestResult {
    for valid in [true, false] {
        let root = git_root("permission-poll")?;
        let app = application(&root, false)?;
        let session = session(&app, &root)?;
        let client = AuthenticatedClientId::new("client_legacy_view").ok_or("client")?;
        let owner = PermissionOwner {
            subject: "subject_view",
            client: &client,
        };
        let data = if valid {
            json!({"sessionID":session.as_str(),"info":{
                "id":session.as_str(),"slug":"legacy","projectID":"prj_view",
                "directory":root.0.to_str().ok_or("directory")?,"title":"view",
                "version":"1","time":{"created":100,"updated":100}}})
        } else {
            json!({"sessionID":session.as_str()})
        };
        {
            let session = session.clone();
            on_app_writer(&app, move |_, inbox| {
                let aggregate = grapt_store::AggregateId::Session(session.clone());
                let writer = inbox.store().fencing_token(&aggregate)?;
                let tx = inbox.store_mut().governed_transaction()?;
                grapt_store::EventStore::append_within(
                    &tx,
                    grapt_store::AppendInput {
                        id: &"evt_legacy_view".parse()?,
                        aggregate,
                        writer,
                        kind_name: "session.deleted",
                        version: EventVersion::new(1).ok_or("version")?,
                        created_ms: 101,
                        data: &data,
                    },
                    &mut [],
                )?;
                tx.commit()?.discard();
                Ok(())
            })?;
        }
        assert!(app.get_record(&session).is_err());
        assert!(polling_page(&app, &owner, Some(&session)).is_err());
        if valid {
            assert!(
                matches!(
                    app.permissions.view.poll(&owner, Some(&session)),
                    Some(Err(crate::permission_view::PollError::MissingSession(_)))
                ),
                "valid v1 deletion should leave an available snapshot without the Session"
            );
            parity(&app, &owner, None)?;
        } else {
            assert!(
                app.permissions.view.allocation_bytes().is_none(),
                "malformed v1 deletion became a valid snapshot"
            );
        }
    }
    Ok(())
}

#[test]
fn four_hundred_sessions_have_a_bounded_measured_generation() -> TestResult {
    let root = git_root("permission-poll")?;
    let app = application(&root, false)?;
    for _ in 0..400 {
        session(&app, &root)?;
    }
    let bytes = app
        .permissions
        .view
        .allocation_bytes()
        .ok_or("400 Session snapshot unavailable")?;
    println!("permission view: 400 Sessions, allocation_bytes={bytes}, max_bytes=1048576");
    assert!(bytes <= 1_048_576);
    Ok(())
}

#[test]
fn row_and_byte_bounds_never_return_a_partial_permission_snapshot() -> TestResult {
    let root = git_root("permission-poll")?;
    let app = application(&root, false)?;
    let session = session(&app, &root)?;
    let client = AuthenticatedClientId::new("client_view").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "subject_view",
        client: &client,
    };
    for index in 0..3 {
        ask(&app, &owner, &session, index, None)?;
    }
    let (rows_short, bytes_short, snapshot) = on_app_writer(&app, |_, inbox| {
        let connection = inbox.store().connection();
        Ok((
            grapt_permission::PermissionHttpSnapshot::read_bounded(connection, 2, 1_048_576)?,
            grapt_permission::PermissionHttpSnapshot::read_bounded(connection, 3, 1)?,
            grapt_permission::PermissionHttpSnapshot::read_bounded(connection, 3, 1_048_576)?,
        ))
    })?;
    assert!(rows_short.is_none());
    assert!(bytes_short.is_none());
    let snapshot = snapshot.ok_or("exact row boundary refused")?;
    assert_eq!(snapshot.list(&owner, None)?.requests.len(), 3);
    Ok(())
}

#[test]
fn a_blocked_checkpoint_cannot_leave_permission_polling_on_a_pending_generation() -> TestResult {
    let root = git_root("permission-poll")?;
    let app = application(&root, true)?;
    let session = session(&app, &root)?;
    let client = AuthenticatedClientId::new("client_barrier").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "subject_barrier",
        client: &client,
    };
    let id = ask(&app, &owner, &session, 950, None)?;
    let reader = rusqlite::Connection::open(root.0.join("database.sqlite3"))?;
    reader.execute_batch("BEGIN; SELECT * FROM permission_request")?;
    {
        let (client, session, id) = (client.clone(), session.clone(), id.clone());
        let decision = app.mint_decision_ids()?;
        on_app_writer(&app, move |app, inbox| {
            let mut permissions = app.lock_permissions();
            inbox.store().connection().busy_timeout(Duration::ZERO)?;
            permissions.reply(
                inbox.store_mut(),
                grapt_permission::PermissionReplyCommand {
                    owner: PermissionOwner {
                        subject: "subject_barrier",
                        client: &client,
                    },
                    session: &session,
                    id: &id,
                    reply: grapt_permission::PermissionHttpReply::Once,
                    project: None,
                    created_ms: 101,
                    decision,
                },
                || {
                    Err(grapt_permission::PermissionHttpError::Replay(
                        "unexpected sibling reply".into(),
                    ))
                },
            )?;
            Ok(())
        })?;
    }
    let stale: String = reader.query_row(
        "SELECT status FROM permission_request WHERE id=?1",
        [id.as_str()],
        |row| row.get(0),
    )?;
    assert_eq!(
        stale, "pending",
        "the external reader still holds its old snapshot"
    );
    parity(&app, &owner, Some(&session))?;
    assert!(polling_page(&app, &owner, Some(&session))
        .map_err(|error| format!("{error:?}"))?
        .requests
        .is_empty());
    reader.execute_batch("COMMIT")?;
    Ok(())
}
