use super::{
    agent, decision, event, past_the_bound, project, store_at, AuthenticatedClientId, CasOutcome,
    EventId, EventLog, PermissionHttpError, PermissionHttpReply, PermissionHttpSource,
    PermissionHttpState, PermissionId, PermissionOwner, PermissionReplyCommand, ProjectId,
    SessionId, TestResult,
};
use grapt_store::EventStore;
use serde_json::json;
use std::error::Error;

#[test]
fn canonical_event_replay_rebuilds_every_http_coordinate_in_a_new_database() -> TestResult {
    let dir = std::env::temp_dir().join(format!(
        "grapt-permission-agent-replay-{}",
        std::process::id()
    ));
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    std::fs::create_dir_all(&dir)?;
    let source_db = dir.join("source.db");
    let rebuilt_db = dir.join("rebuilt.db");
    let session: SessionId = "ses_agent_replay".parse()?;
    let id: PermissionId = "per_agent_replay".parse()?;
    let rule_id: PermissionId = "per_agent_rule".parse()?;
    let client = AuthenticatedClientId::new("client-agent-replay").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "human-agent-replay",
        client: &client,
    };
    let project = project()?;
    {
        let mut store = store_at(Some(&source_db), &session)?;
        let mut state = PermissionHttpState::default();
        assert_eq!(
            state.create(
                &mut store,
                &owner,
                &event("evt_agentrule")?,
                &rule_id,
                &session,
                &agent()?,
                &[],
                &project,
                "egress",
                &["api.example.test".to_owned()],
                Some(&["*.example.test".to_owned()]),
                None,
                None,
                31,
            )?,
            grapt_permission::PermissionCreateEffect::Ask
        );
        state.reply(
            &mut store,
            PermissionReplyCommand {
                owner: owner.clone(),
                session: &session,
                id: &rule_id,
                reply: PermissionHttpReply::Always,
                project: Some(&project),
                created_ms: 32,
                decision: decision("agentrule")?,
            },
            || Err(PermissionHttpError::Identity("no cascade".to_owned())),
        )?;
        let metadata = serde_json::json!({"reason": "replay witness"});
        let rules = PermissionHttpState::saved_rules(&store, Some(&project))?;
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].project, project);
        assert_eq!(rules[0].action, "egress");
        assert_eq!(rules[0].resource, "*.example.test");
        assert!(PermissionHttpState::saved_rules(
            &store,
            Some(&ProjectId::new("prj_other").ok_or("project")?)
        )?
        .is_empty());
        let source = PermissionHttpSource::Tool {
            message_id: "msg-replay".to_owned(),
            call_id: "call-replay".to_owned(),
        };
        assert_eq!(
            state.create(
                &mut store,
                &owner,
                &event("evt_agentask")?,
                &id,
                &session,
                &agent()?,
                &[],
                &project,
                "write",
                &["/work/ask".to_owned()],
                Some(&["/work/*".to_owned()]),
                Some(&metadata),
                Some(&source),
                33,
            )?,
            grapt_permission::PermissionCreateEffect::Ask
        );
        let asked: (String, String, String, String) = store.connection().query_row(
            "SELECT type, json_extract(data, '$.agentID'),
                    json_extract(data, '$.ownerSubject'), json_extract(data, '$.ownerClient')
             FROM event WHERE id = 'evt_agentask'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        assert_eq!(
            asked,
            (
                "permission.asked.2".to_owned(),
                "agt_http".to_owned(),
                "human-agent-replay".to_owned(),
                "client-agent-replay".to_owned()
            ),
            "canonical asked v2 must carry every owner and agent coordinate"
        );
    }

    let log = EventLog::open_read_only(&source_db)?;
    let mut store = store_at(Some(&rebuilt_db), &session)?;
    let before: i64 =
        store
            .connection()
            .query_row("SELECT COUNT(*) FROM permission_request", [], |row| {
                row.get(0)
            })?;
    assert_eq!(
        before, 0,
        "the counterexample destination must be a new database"
    );
    assert_eq!(
        PermissionHttpState::rebuild_from_event_log(&mut store, &log)?,
        3,
        "the rebuild must consume the complete canonical source log"
    );
    {
        let rebuilt = PermissionHttpState::default();
        let rows = rebuilt.list(&store, &owner, Some(&session))?;
        assert_eq!(
            rows.requests.len(),
            1,
            "fresh replay must restore adjunct request authority"
        );
        assert_eq!(rows.requests[0].id, id);
        assert_eq!(
            rows.requests[0].agent.as_str(),
            "agt_http",
            "fresh replay must retain the exact agent coordinate"
        );
        assert_eq!(rows.requests[0].resources, vec!["/work/ask"]);
        assert_eq!(rows.requests[0].save, Some(vec!["/work/*".to_owned()]));
        assert_eq!(
            rows.requests[0].metadata,
            Some(serde_json::json!({"reason": "replay witness"}))
        );
        assert_eq!(
            rows.requests[0].source,
            Some(PermissionHttpSource::Tool {
                message_id: "msg-replay".to_owned(),
                call_id: "call-replay".to_owned(),
            })
        );
    }
    let rebuilt = PermissionHttpState::default();
    assert_eq!(
        rebuilt.preview_tool(
            &store,
            &session,
            &[],
            &project,
            "egress",
            &["cdn.example.test".to_owned()],
            None,
            false,
            None,
        )?,
        grapt_permission::PermissionCreateEffect::Ask,
        "legacy wildcard text must not gain authority over another literal"
    );
    let export = grapt_store::export_canonical(store.connection())?;
    let replay_rows = |table: &str| {
        export
            .event_replayable
            .iter()
            .find(|digest| digest.table == table)
            .map(|digest| digest.rows)
    };
    assert_eq!(replay_rows("permission_http_request"), Some(2));
    assert_eq!(replay_rows("permission_http_rule"), Some(1));
    assert!(
        export
            .mutable_only
            .iter()
            .all(|digest| !digest.table.starts_with("permission_http_")),
        "replay-derived permission HTTP state must not remain classified mutable-only"
    );
    // Fail after replay has cleared the destination and applied the earlier ask.
    let tx = store.governed_transaction()?;
    tx.execute_batch(
        "CREATE TEMP TRIGGER refuse_replay BEFORE INSERT ON permission_http_request
         WHEN NEW.id = 'per_agent_replay' BEGIN
           SELECT RAISE(ABORT, 'fixture replay constraint');
         END",
    )?;
    tx.commit()?.discard();
    use grapt_permission::service::PermissionProjectionError;
    let Err(error @ PermissionHttpError::Projection(PermissionProjectionError::Sqlite(_))) =
        PermissionHttpState::rebuild_from_event_log(&mut store, &log)
    else {
        return Err("replay did not surface its SQLite failure".into());
    };
    let cause = error
        .source()
        .and_then(Error::source)
        .and_then(|source| source.downcast_ref::<rusqlite::Error>())
        .ok_or("missing SQLite replay source")?;
    assert_eq!(
        cause.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
    assert_eq!(
        error.to_string(),
        "permission event replay refused: fixture replay constraint"
    );
    let rows = rebuilt.list(&store, &owner, Some(&session))?;
    assert_eq!(
        rows.requests.first().map(|request| &request.id),
        Some(&id),
        "failed replay must restore the existing row"
    );
    assert_replay_log_read_failure_rolls_back(&mut store, &owner, &session, &dir)?;
    drop(store);
    drop(log);
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

fn assert_replay_log_read_failure_rolls_back(
    store: &mut EventStore,
    owner: &PermissionOwner<'_>,
    session: &SessionId,
    dir: &std::path::Path,
) -> TestResult {
    let rebuilt = PermissionHttpState::default();
    let rows = rebuilt.list(store, owner, Some(session))?;
    let unreadable_path = dir.join("uninitialized.db");
    drop(rusqlite::Connection::open(&unreadable_path)?);
    let unreadable_log = EventLog::open_read_only(&unreadable_path)?;
    let legacy = unreadable_log
        .for_each_in_replay_order(|_| {})
        .err()
        .ok_or("uninitialized event log was readable")?
        .to_string();
    let error = PermissionHttpState::rebuild_from_event_log(store, &unreadable_log)
        .err()
        .ok_or("replay read an uninitialized event log")?;
    let log_error = error
        .source()
        .and_then(|source| source.downcast_ref::<grapt_store::log::LogError>())
        .ok_or("replay lost its event-log error")?;
    assert!(log_error
        .source()
        .and_then(|source| source.downcast_ref::<rusqlite::Error>())
        .is_some());
    assert_eq!(
        error.to_string(),
        format!("permission event replay refused: {legacy}")
    );
    assert_eq!(
        rebuilt.list(store, owner, Some(session))?,
        rows,
        "an event-log read failure must restore the existing rows"
    );
    Ok(())
}

struct GrantRequest<'a> {
    event: &'a str,
    id: &'a PermissionId,
    action: &'a str,
    resource: &'a str,
    save: bool,
    created_ms: i64,
}

fn create_grant_request(
    state: &mut PermissionHttpState,
    store: &mut EventStore,
    owner: &PermissionOwner<'_>,
    session: &SessionId,
    project: &ProjectId,
    req: GrantRequest<'_>,
) -> Result<grapt_permission::PermissionCreateEffect, Box<dyn std::error::Error>> {
    let resources = [req.resource.to_owned()];
    let save = req.save.then_some(resources.as_slice());
    Ok(state.create(
        store,
        owner,
        &event(req.event)?,
        req.id,
        session,
        &agent()?,
        &[],
        project,
        req.action,
        &resources,
        save,
        None,
        None,
        req.created_ms,
    )?)
}

#[test]
fn live_sqlite_projection_failure_retains_its_source_and_rolls_back() -> TestResult {
    let session = "ses_live_projection".parse()?;
    let id = "per_live_projection".parse()?;
    let client = AuthenticatedClientId::new("client-live-projection").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "human-live-projection",
        client: &client,
    };
    let mut store = store_at(None, &session)?;
    let mut state = PermissionHttpState::default();
    let tx = store.governed_transaction()?;
    tx.execute_batch(
        "CREATE TEMP TRIGGER refuse_live BEFORE INSERT ON permission_http_request
         BEGIN SELECT RAISE(ABORT, 'fixture live constraint'); END",
    )?;
    tx.commit()?.discard();

    let error = create_grant_request(
        &mut state,
        &mut store,
        &owner,
        &session,
        &project()?,
        GrantRequest {
            event: "evt_live_projection",
            id: &id,
            action: "write",
            resource: "/work/live",
            save: false,
            created_ms: 0,
        },
    )
    .err()
    .ok_or("projection committed despite the SQLite refusal")?;
    let Some(PermissionHttpError::Store(write_error)) = error.downcast_ref() else {
        return Err("live projection did not return a permission write error".into());
    };
    let sqlite = error
        .source()
        .and_then(|source| source.downcast_ref::<rusqlite::Error>())
        .ok_or("live projection lost its SQLite error")?;
    assert_eq!(
        sqlite.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
    assert_eq!(
        error.to_string(),
        "projector permission failed: fixture live constraint"
    );
    assert!(!write_error.is_storage_failure());

    let (request, event): (bool, bool) = store.connection().query_row(
        "SELECT EXISTS(SELECT 1 FROM permission_request WHERE id = ?1),
                EXISTS(SELECT 1 FROM event WHERE id = 'evt_live_projection')",
        [id.as_str()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!((request, event), (false, false));
    Ok(())
}

fn reply_grant(
    state: &mut PermissionHttpState,
    store: &mut EventStore,
    command: PermissionReplyCommand<'_>,
) -> Result<grapt_permission::PermissionReplyEffect, PermissionHttpError> {
    state.reply(store, command, || {
        Err(PermissionHttpError::Identity("no cascade".to_owned()))
    })
}

#[test]
fn session_and_always_grants_reuse_only_matching_saved_resources() -> TestResult {
    let session: SessionId = "ses_grants".parse()?;
    let client = AuthenticatedClientId::new("client-grants").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "human-grants",
        client: &client,
    };
    let project = project()?;
    let mut store = store_at(None, &session)?;
    let mut state = PermissionHttpState::default();

    assert_session_grant_reuse_and_withdrawal(&mut state, &mut store, &owner, &session, &project)?;
    assert_always_grant_survives_reconstruction(&mut state, &mut store, &owner, &session, &project)
}

fn assert_session_grant_reuse_and_withdrawal(
    state: &mut PermissionHttpState,
    store: &mut EventStore,
    owner: &PermissionOwner<'_>,
    session: &SessionId,
    project: &ProjectId,
) -> TestResult {
    let session_request: PermissionId = "per_session_grant".parse()?;
    assert_eq!(
        create_grant_request(
            state,
            store,
            owner,
            session,
            project,
            GrantRequest {
                event: "evt_sessiongrant",
                id: &session_request,
                action: "write",
                resource: "/work/one",
                save: true,
                created_ms: 40,
            },
        )?,
        grapt_permission::PermissionCreateEffect::Ask
    );
    assert_eq!(
        reply_grant(
            state,
            store,
            PermissionReplyCommand {
                owner: owner.clone(),
                session,
                id: &session_request,
                reply: PermissionHttpReply::Session,
                project: Some(project),
                created_ms: 41,
                decision: decision("sessiongrant")?,
            },
        )?,
        CasOutcome::Applied
    );
    let matching: PermissionId = "per_session_matching".parse()?;
    let match_req = GrantRequest {
        event: "evt_sessionmatch",
        id: &matching,
        action: "write",
        resource: "/work/one",
        save: false,
        created_ms: 42,
    };
    assert_eq!(
        create_grant_request(state, store, owner, session, project, match_req)?,
        grapt_permission::PermissionCreateEffect::Allow,
        "matching Session scope must reuse authority"
    );
    let nonmatching: PermissionId = "per_session_nonmatching".parse()?;
    let miss_req = GrantRequest {
        event: "evt_sessionmiss",
        id: &nonmatching,
        action: "write",
        resource: "/outside/two",
        save: false,
        created_ms: 43,
    };
    assert_eq!(
        create_grant_request(state, store, owner, session, project, miss_req)?,
        grapt_permission::PermissionCreateEffect::Ask,
        "a nonmatching resource must ask again"
    );
    assert_eq!(state.session_rules(session)?.len(), 1);
    state.revoke_session_rule(session, "write", "/work/one");
    assert!(state.session_rules(session)?.is_empty());
    let withdrawn: PermissionId = "per_session_withdrawn".parse()?;
    let req = GrantRequest {
        event: "evt_sessionwithdrawn",
        id: &withdrawn,
        action: "write",
        resource: "/work/one",
        save: false,
        created_ms: 43,
    };
    assert_eq!(
        create_grant_request(state, store, owner, session, project, req)?,
        grapt_permission::PermissionCreateEffect::Ask,
        "withdrawn session consent must ask again"
    );
    Ok(())
}

fn assert_always_grant_survives_reconstruction(
    state: &mut PermissionHttpState,
    store: &mut EventStore,
    owner: &PermissionOwner<'_>,
    session: &SessionId,
    project: &ProjectId,
) -> TestResult {
    let always_request: PermissionId = "per_always_grant".parse()?;
    create_grant_request(
        state,
        store,
        owner,
        session,
        project,
        GrantRequest {
            event: "evt_alwaysgrant",
            id: &always_request,
            action: "egress",
            resource: "api.example.test",
            save: true,
            created_ms: 44,
        },
    )?;
    reply_grant(
        state,
        store,
        PermissionReplyCommand {
            owner: owner.clone(),
            session,
            id: &always_request,
            reply: PermissionHttpReply::Always,
            project: Some(project),
            created_ms: 45,
            decision: decision("alwaysgrant")?,
        },
    )?;
    let mut durable = PermissionHttpState::default();
    let durable_match: PermissionId = "per_always_matching".parse()?;
    assert_eq!(
        create_grant_request(
            &mut durable,
            store,
            owner,
            session,
            project,
            GrantRequest {
                event: "evt_alwaysmatch",
                id: &durable_match,
                action: "egress",
                resource: "api.example.test",
                save: false,
                created_ms: 46,
            },
        )?,
        grapt_permission::PermissionCreateEffect::Allow,
        "Always scope must survive process-state reconstruction"
    );
    let durable_miss: PermissionId = "per_always_nonmatching".parse()?;
    assert_eq!(
        create_grant_request(
            &mut durable,
            store,
            owner,
            session,
            project,
            GrantRequest {
                event: "evt_alwaysmiss",
                id: &durable_miss,
                action: "egress",
                resource: "example.invalid",
                save: false,
                created_ms: 47,
            },
        )?,
        grapt_permission::PermissionCreateEffect::Ask
    );
    Ok(())
}

#[test]
fn reject_cascade_keyset_batches_every_open_sibling_beyond_one_page() -> TestResult {
    let session: SessionId = "ses_cascade_pages".parse()?;
    let client = AuthenticatedClientId::new("client-cascade-pages").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "human-cascade-pages",
        client: &client,
    };
    let project = project()?;
    let mut store = store_at(None, &session)?;
    let mut state = PermissionHttpState::default();
    let primary: PermissionId = "per_cascade_primary".parse()?;
    state.create(
        &mut store,
        &owner,
        &event("evt_cascadeprimary")?,
        &primary,
        &session,
        &agent()?,
        &[],
        &project,
        "write",
        &[],
        None,
        None,
        None,
        50,
    )?;
    for index in 0..130usize {
        let id: PermissionId = format!("per_cascade{index:03}").parse()?;
        let event_id: EventId = format!("evt_cascade{index:03}").parse()?;
        let agent = agent()?;
        past_the_bound(&mut store, |store| {
            state.create(
                store,
                &owner,
                &event_id,
                &id,
                &session,
                &agent,
                &[],
                &project,
                "write",
                &[],
                None,
                None,
                None,
                50,
            )
        })?;
    }
    let tx = store.governed_transaction()?;
    tx.execute(
        "UPDATE permission_request SET status = 'suspended', suspended_reason = 'shutdown'
         WHERE id IN (SELECT id FROM permission_request WHERE id != ?1 ORDER BY id LIMIT 65)",
        [primary.as_str()],
    )?;
    tx.commit()?.discard();
    let mut minted = 0usize;
    state.reply(
        &mut store,
        PermissionReplyCommand {
            owner: owner.clone(),
            session: &session,
            id: &primary,
            reply: PermissionHttpReply::Reject,
            project: Some(&project),
            created_ms: 51,
            decision: decision("cascadeprimary")?,
        },
        || {
            let current = minted;
            minted = minted.saturating_add(1);
            decision(&format!("cascade{current:03}"))
                .map_err(|error| PermissionHttpError::Identity(error.to_string()))
        },
    )?;
    assert_eq!(
        minted, 130,
        "every pending and suspended sibling must settle"
    );
    let remaining: i64 = store.connection().query_row(
        "SELECT COUNT(*) FROM permission_request WHERE status IN ('pending', 'suspended')",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        remaining, 0,
        "no residual open sibling may survive page one"
    );
    Ok(())
}

#[test]
fn open_list_reports_truncation_and_get_does_not_inherit_its_page_limit() -> TestResult {
    let session: SessionId = "ses_list_pages".parse()?;
    let client = AuthenticatedClientId::new("client-list-pages").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "human-list-pages",
        client: &client,
    };
    let project = project()?;
    let mut store = store_at(None, &session)?;
    let mut state = PermissionHttpState::default();
    let oldest: PermissionId = "per_page000".parse()?;
    for index in 0..129usize {
        let id: PermissionId = format!("per_page{index:03}").parse()?;
        let event_id: EventId = format!("evt_page{index:03}").parse()?;
        let agent = agent()?;
        past_the_bound(&mut store, |store| {
            state.create(
                store,
                &owner,
                &event_id,
                &id,
                &session,
                &agent,
                &[],
                &project,
                "read",
                &[],
                None,
                None,
                None,
                60,
            )
        })?;
    }
    let page = state.list(&store, &owner, Some(&session))?;
    assert_eq!(page.requests.len(), 128);
    assert!(
        page.has_more,
        "a bounded list must disclose its omitted live row"
    );
    let fetched = match state.get(&store, &owner, &session, &oldest) {
        Ok(request) => request,
        Err(error) => {
            panic!("get must query its identity directly instead of searching page one: {error}")
        }
    };
    assert_eq!(
        fetched.id, oldest,
        "get must query its identity directly instead of searching page one"
    );
    state.reply(
        &mut store,
        PermissionReplyCommand {
            owner: owner.clone(),
            session: &session,
            id: &oldest,
            reply: PermissionHttpReply::Once,
            project: Some(&project),
            created_ms: 61,
            decision: decision("pageoldest")?,
        },
        || Err(PermissionHttpError::Identity("no cascade".to_owned())),
    )?;
    assert!(matches!(
        state.get(&store, &owner, &session, &oldest),
        Err(PermissionHttpError::NotFound(found)) if found == oldest
    ));
    let after = state.list(&store, &owner, Some(&session))?;
    assert_eq!(after.requests.len(), 128);
    assert!(
        !after.has_more,
        "terminal rows are excluded from the open list"
    );
    Ok(())
}

#[test]
fn historical_replay_keeps_an_overlong_saved_action() -> TestResult {
    use super::{AggregateId, AppendInput, EventVersion};

    let dir = std::env::temp_dir().join(format!(
        "grapt-permission-legacy-replay-{}",
        std::process::id()
    ));
    std::fs::create_dir(&dir)?;
    let source = dir.join("legacy.db");
    let session: SessionId = "ses_legacy_action".parse()?;
    let aggregate = AggregateId::Session(session.clone());
    let action = "é".repeat(513);
    let events = [
        (
            "evt_legacy_asked",
            "permission.asked",
            2,
            json!({
                "id": "per_legacy_action", "sessionID": session.as_str(), "action": action,
                "agentID": agent()?.as_str(), "projectID": project()?.as_str(),
                "resources": ["sample"], "save": ["sample"], "metadata": null, "source": null,
                "ownerSubject": "human-test", "ownerClient": "client-test"
            }),
        ),
        (
            "evt_legacy_reply",
            "permission.replied",
            2,
            json!({
                "requestID": "per_legacy_action", "sessionID": session.as_str(), "reply": "always",
                "principal": "human-test", "clientID": "client-test", "replyRequestID": "req-legacy",
                "nonce": "nonce-legacy", "source": "direct-reply"
            }),
        ),
    ];
    {
        // Seed the committed canonical facts using the store's governed append path.
        let mut store = store_at(Some(&source), &session)?;
        let held = store.held_writers();
        let tx = store.governed_transaction()?;
        for (id, kind_name, version, data) in &events {
            EventStore::append_within(
                &tx,
                AppendInput {
                    id: &event(id)?,
                    aggregate: aggregate.clone(),
                    writer: held.token(&aggregate)?,
                    kind_name,
                    version: EventVersion::new(*version).ok_or("version")?,
                    created_ms: i64::from(*version),
                    data,
                },
                &mut [],
            )?;
        }
        tx.commit()?.discard();
    }
    let log = EventLog::open_read_only(&source)?;
    let mut target = store_at(None, &session)?;
    assert_eq!(
        PermissionHttpState::rebuild_from_event_log(&mut target, &log)?,
        2
    );
    drop(log);
    std::fs::remove_dir_all(&dir)?;
    let project = project()?;
    let rules = PermissionHttpState::saved_rules(&target, Some(&project))?;
    let [rule] = rules.as_slice() else {
        return Err("expected exactly one restored saved rule".into());
    };
    assert_eq!(rule.project, project);
    assert_eq!(rule.action, action);
    assert_eq!(rule.resource, "sample");
    Ok(())
}

#[test]
fn oversized_pending_save_cannot_commit_a_durable_reply() -> TestResult {
    let session: SessionId = "ses_save_bound".parse()?;
    let id: PermissionId = "per_save_bound".parse()?;
    let client = AuthenticatedClientId::new("client-save-bound").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "save-bound",
        client: &client,
    };
    let project = project()?;
    let mut store = store_at(None, &session)?;
    let mut state = PermissionHttpState::default();
    let save = ["sample".to_owned()];
    let overlong_action = "é".repeat(513);
    let create = |state: &mut PermissionHttpState, store: &mut EventStore, action: &str| {
        state
            .create(
                store,
                &owner,
                &event("evt_savebound")?,
                &id,
                &session,
                &agent()?,
                &[],
                &project,
                action,
                &save,
                Some(&save),
                None,
                None,
                31,
            )
            .map_err(Box::<dyn std::error::Error>::from)
    };
    assert!(create(&mut state, &mut store, &overlong_action).is_err());
    assert_eq!(
        create(&mut state, &mut store, "write")?,
        grapt_permission::PermissionCreateEffect::Ask,
    );
    // Model a pending row admitted before the saved-resource limit was enforced.
    let legacy = serde_json::to_string(&["é".repeat(4097)])?;
    let tx = store.governed_transaction()?;
    assert_eq!(
        tx.execute(
            "UPDATE permission_http_request SET save_json = ?1 WHERE id = ?2",
            rusqlite::params![legacy, id.as_str()],
        )?,
        1,
    );
    tx.commit()?.discard();
    let decision = decision("savebound")?;
    let reply = state.reply(
        &mut store,
        PermissionReplyCommand {
            owner,
            session: &session,
            id: &id,
            reply: PermissionHttpReply::Always,
            project: Some(&project),
            created_ms: 32,
            decision: decision.clone(),
        },
        || Err(PermissionHttpError::Identity("no cascade".to_owned())),
    );
    assert!(matches!(
        reply,
        Err(PermissionHttpError::Domain(
            grapt_permission::PermissionError::InvalidAction { .. }
        )),
    ));
    let (status, replied): (String, bool) = store.connection().query_row(
        "SELECT status, EXISTS(SELECT 1 FROM event WHERE id = ?2)
         FROM permission_request WHERE id = ?1",
        rusqlite::params![id.as_str(), decision.event.as_str()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!((status.as_str(), replied), ("pending", false));
    assert!(PermissionHttpState::saved_rules(&store, Some(&project))?.is_empty());
    Ok(())
}
