use std::path::Path;

use grapt_permission::{
    DecisionIds, PendingToolEffect, PermissionHttpError, PermissionHttpReply, PermissionHttpSource,
    PermissionHttpState, PermissionOwner, PermissionReplyCommand, ToolAuthorizationError,
    ToolPermissionAuthority, MAX_PENDING_TOOL_PERMISSIONS,
};
use grapt_store::{AggregateId, AppendInput, EventLog, EventStore};
use grapt_types::{
    AgentId, AuthenticatedClientId, CapabilityId, CasOutcome, DecisionNonce, EffectClass,
    EgressAuthority, EventId, EventVersion, FilesystemAuthority, PermissionId, ProjectId,
    RealizedEnforcement, RequestId, ResolvedCapability, SessionId,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn store_at(
    path: Option<&Path>,
    session: &SessionId,
) -> Result<EventStore, Box<dyn std::error::Error>> {
    let mut store = match path {
        Some(path) => EventStore::open(path, "0.0.1")?,
        None => EventStore::open_in_memory()?,
    };
    store.elect_writer(&AggregateId::Session(session.clone()))?;
    PermissionHttpState::initialize(&mut store)?;
    Ok(store)
}

/// Record an ask past the open-request admission bound, as a store written
/// before that bound holds it: the open rows are parked while the real ask
/// commits and reopened after, so every canonical ask and projection is real.
fn past_the_bound<T, E: Into<Box<dyn std::error::Error>>>(
    store: &mut EventStore,
    ask: impl FnOnce(&mut EventStore) -> Result<T, E>,
) -> Result<T, Box<dyn std::error::Error>> {
    let park = |store: &mut EventStore, sql: &str| -> TestResult {
        let tx = store.governed_transaction()?;
        tx.execute(sql, [])?;
        tx.commit()?.discard();
        Ok(())
    };
    park(
        store,
        "UPDATE permission_request SET status = 'parked-' || status
         WHERE status IN ('pending', 'suspended')",
    )?;
    let asked = ask(store).map_err(Into::into);
    park(
        store,
        "UPDATE permission_request SET status = substr(status, 8)
         WHERE status LIKE 'parked-%'",
    )?;
    asked
}

fn project() -> Result<ProjectId, Box<dyn std::error::Error>> {
    ProjectId::new("prj_http").ok_or_else(|| "project id".into())
}

fn agent() -> Result<AgentId, Box<dyn std::error::Error>> {
    AgentId::new("agt_http".to_owned()).ok_or_else(|| "agent id".into())
}

fn event(raw: &str) -> Result<EventId, Box<dyn std::error::Error>> {
    Ok(raw.parse()?)
}

fn decision(suffix: &str) -> Result<DecisionIds, Box<dyn std::error::Error>> {
    Ok(DecisionIds {
        event: format!("evt_reply{suffix}").parse()?,
        request: RequestId::new(format!("req-{suffix}")).ok_or("request id")?,
        nonce: DecisionNonce::new(format!("nonce-{suffix}")).ok_or("nonce")?,
    })
}

fn tool_capability() -> CapabilityId {
    CapabilityId::derive(&ResolvedCapability::new(
        EffectClass::FilesystemRead,
        None,
        FilesystemAuthority::default(),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    ))
}

struct ToolHarness {
    session: SessionId,
    client: AuthenticatedClientId,
    subject: &'static str,
    project: ProjectId,
    agent: AgentId,
    store: EventStore,
    state: PermissionHttpState,
    authority: ToolPermissionAuthority,
}

impl ToolHarness {
    fn new(
        session: &str,
        client: &str,
        subject: &'static str,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let session: SessionId = session.parse()?;
        let client = AuthenticatedClientId::new(client).ok_or("client")?;
        let store = store_at(None, &session)?;
        Ok(Self {
            session,
            client,
            subject,
            project: project()?,
            agent: agent()?,
            store,
            state: PermissionHttpState::default(),
            authority: ToolPermissionAuthority::default(),
        })
    }

    fn begin_read(
        &mut self,
        event_id: &EventId,
        id: &PermissionId,
        resource: &str,
        created_ms: i64,
    ) -> Result<PendingToolEffect, PermissionHttpError> {
        let owner = PermissionOwner {
            subject: self.subject,
            client: &self.client,
        };
        self.state.begin_tool(
            &mut self.store,
            &self.authority,
            tool_capability(),
            &owner,
            event_id,
            id,
            &self.session,
            &self.agent,
            &[],
            &self.project,
            "read",
            &[resource.to_owned()],
            None,
            None,
            None,
            created_ms,
            None,
            true,
            false,
            None,
        )
    }

    fn fill_pending(
        &mut self,
        prefix: &str,
        resource_prefix: &str,
        count: usize,
    ) -> Result<Vec<PendingToolEffect>, Box<dyn std::error::Error>> {
        let mut pending = Vec::with_capacity(count);
        for ordinal in 0..count {
            let id: PermissionId = format!("per_{prefix}_{ordinal}").parse()?;
            let evt = event(&format!("evt_{prefix}_{ordinal}"))?;
            let resource = format!("{resource_prefix}-{ordinal}");
            pending.push(self.begin_read(&evt, &id, &resource, i64::try_from(ordinal)?)?);
        }
        Ok(pending)
    }

    fn reply_once(
        &mut self,
        id: &PermissionId,
        created_ms: i64,
        decision: DecisionIds,
    ) -> Result<grapt_permission::PermissionReplyEffect, PermissionHttpError> {
        let owner = PermissionOwner {
            subject: self.subject,
            client: &self.client,
        };
        self.state.reply(
            &mut self.store,
            PermissionReplyCommand {
                owner,
                session: &self.session,
                id,
                reply: PermissionHttpReply::Once,
                project: None,
                created_ms,
                decision,
            },
            || Err(PermissionHttpError::Identity("no cascade".to_owned())),
        )
    }
}

struct BasicAsk<'a> {
    event: &'a str,
    id: &'a PermissionId,
    action: &'a str,
    resources: &'a [&'a str],
    created_ms: i64,
}

fn create_basic_ask(
    state: &mut PermissionHttpState,
    store: &mut EventStore,
    owner: &PermissionOwner<'_>,
    session: &SessionId,
    ask: BasicAsk<'_>,
) -> TestResult {
    let resources: Vec<String> = ask.resources.iter().map(|s| (*s).to_owned()).collect();
    state.create(
        store,
        owner,
        &event(ask.event)?,
        ask.id,
        session,
        &agent()?,
        &[],
        &project()?,
        ask.action,
        &resources,
        None,
        None,
        None,
        ask.created_ms,
    )?;
    Ok(())
}

fn count_events(store: &EventStore, event_type: &str) -> Result<i64, rusqlite::Error> {
    store.connection().query_row(
        "SELECT COUNT(*) FROM event WHERE type = ?1",
        [event_type],
        |row| row.get(0),
    )
}

#[tokio::test]
async fn sixty_fifth_tool_ask_creates_zero_orphan_and_reconciles_truthfully() -> TestResult {
    let mut harness = ToolHarness::new(
        "ses_tool_capacity",
        "client-tool-capacity",
        "human-tool-capacity",
    )?;
    let mut pending =
        harness.fill_pending("tool_capacity", "file", MAX_PENDING_TOOL_PERMISSIONS)?;

    let overflow_id: PermissionId = "per_tool_capacity_64".parse()?;
    let overflow = harness.begin_read(&event("evt_tool_capacity_64")?, &overflow_id, "file-64", 64);
    assert!(
        matches!(
            overflow,
            Err(PermissionHttpError::ToolAuthority(
                ToolAuthorizationError::PendingBound(MAX_PENDING_TOOL_PERMISSIONS)
            ))
        ),
        "the 65th tool ask did not fail at the process-local capacity boundary"
    );
    assert_eq!(
        count_events(&harness.store, "permission.asked.2")?,
        64,
        "the 65th capacity refusal created a durable orphan"
    );
    assert!(
        matches!(
            harness.reply_once(&overflow_id, 65, decision("tool_capacity_overflow")?),
            Err(PermissionHttpError::NotFound(_))
        ),
        "the uncommitted 65th ask falsely accepted a reply"
    );

    let first_id: PermissionId = "per_tool_capacity_0".parse()?;
    let mut reply = harness.reply_once(&first_id, 66, decision("tool_capacity_first")?)?;
    let committed = reply
        .take_committed()
        .ok_or("the first reply omitted its committed authority proof")?;
    harness.authority.settle(committed)?;
    let first = pending.remove(0);
    assert_eq!(
        first.consume_and_run(|capability| capability).await?,
        tool_capability(),
        "the committed reply did not release exactly its reserved effect"
    );
    let retry = harness.reply_once(&first_id, 67, decision("tool_capacity_first")?)?;
    assert_eq!(retry.outcome(), CasOutcome::Applied);

    let replacement_id: PermissionId = "per_tool_capacity_replacement".parse()?;
    pending.push(harness.begin_read(
        &event("evt_tool_capacity_replacement")?,
        &replacement_id,
        "replacement",
        68,
    )?);
    assert_eq!(pending.len(), MAX_PENDING_TOOL_PERMISSIONS);
    Ok(())
}

#[test]
fn failed_ask_commit_rolls_back_its_reserved_capacity() -> TestResult {
    let mut harness = ToolHarness::new(
        "ses_tool_rollback",
        "client-tool-rollback",
        "human-tool-rollback",
    )?;
    let mut pending = harness.fill_pending(
        "tool_rollback",
        "rollback",
        MAX_PENDING_TOOL_PERMISSIONS - 1,
    )?;

    let conflict = event("evt_tool_rollback_conflict")?;
    let aggregate = AggregateId::Session(harness.session.clone());
    let writer = harness.store.fencing_token(&aggregate)?;
    let version = EventVersion::new(1).ok_or("event version")?;
    harness
        .store
        .append(
            AppendInput {
                id: &conflict,
                aggregate,
                writer,
                kind_name: "session.created",
                version,
                created_ms: 63,
                data: &serde_json::json!({"sessionID": harness.session.as_str()}),
            },
            &mut [],
        )?
        .1
        .discard();
    let conflicted_id: PermissionId = "per_tool_rollback_conflict".parse()?;
    assert!(
        harness
            .begin_read(&conflict, &conflicted_id, "conflict", 64)
            .is_err(),
        "the conflicting durable ask unexpectedly committed"
    );

    let final_id: PermissionId = "per_tool_rollback_final".parse()?;
    pending.push(harness.begin_read(&event("evt_tool_rollback_final")?, &final_id, "final", 65)?);
    assert_eq!(
        pending.len(),
        MAX_PENDING_TOOL_PERMISSIONS,
        "the failed durable ask leaked its reserved capacity"
    );
    Ok(())
}

fn assert_v2_reply_attribution(store: &EventStore) -> TestResult {
    let (principal, stored_client, request, nonce): (String, String, String, String) =
        store.connection().query_row(
            "SELECT json_extract(data, '$.principal'), json_extract(data, '$.clientID'),
                    json_extract(data, '$.replyRequestID'), json_extract(data, '$.nonce')
             FROM event WHERE type = 'permission.replied.2'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    assert_eq!(
        principal, "human-alpha",
        "v2 reply attribution must preserve the authenticated principal"
    );
    assert_eq!(
        stored_client, "client-http",
        "v2 reply attribution must preserve the authenticated client"
    );
    assert_eq!(
        request, "req-http",
        "v2 reply attribution must preserve the reply request identity"
    );
    assert_eq!(
        nonce, "nonce-http",
        "v2 reply attribution must preserve the reply nonce"
    );
    Ok(())
}

#[test]
fn ask_list_and_reply_commit_typed_v2_attribution() -> TestResult {
    let session: SessionId = "ses_http".parse()?;
    let id: PermissionId = "per_http".parse()?;
    let client = AuthenticatedClientId::new("client-http").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "human-alpha",
        client: &client,
    };
    let mut store = store_at(None, &session)?;
    let mut state = PermissionHttpState::default();
    create_basic_ask(
        &mut state,
        &mut store,
        &owner,
        &session,
        BasicAsk {
            event: "evt_askhttp",
            id: &id,
            action: "write",
            resources: &["/work/file"],
            created_ms: 10,
        },
    )?;

    let listed = state.list(&store, &owner, Some(&session))?;
    assert_eq!(listed.requests.len(), 1);
    assert_eq!(listed.requests[0].id, id);
    assert_eq!(listed.requests[0].resources, vec!["/work/file"]);

    let ids = decision("http")?;
    let reply_once = |state: &mut PermissionHttpState,
                      store: &mut EventStore,
                      created_ms: i64,
                      decision: DecisionIds,
                      err_msg: &'static str| {
        state.reply(
            store,
            PermissionReplyCommand {
                owner: owner.clone(),
                session: &session,
                id: &id,
                reply: PermissionHttpReply::Once,
                project: None,
                created_ms,
                decision,
            },
            || Err(PermissionHttpError::Identity(err_msg.to_owned())),
        )
    };
    assert_eq!(
        reply_once(
            &mut state,
            &mut store,
            11,
            ids.clone(),
            "unexpected cascade mint"
        )?,
        CasOutcome::Applied
    );
    assert_v2_reply_attribution(&store)?;
    let retry = DecisionIds {
        event: event("evt_replyretry")?,
        request: ids.request.clone(),
        nonce: ids.nonce.clone(),
    };
    assert_eq!(
        reply_once(&mut state, &mut store, 12, retry, "retry must not mint")?,
        CasOutcome::Applied,
        "an exact client retry must reconcile to the settled outcome"
    );
    assert_eq!(
        count_events(&store, "permission.replied.2")?,
        1,
        "an exact retry must not append a second event"
    );
    Ok(())
}

fn assert_wrong_owner_refused(
    state: &PermissionHttpState,
    store: &EventStore,
    client: &AuthenticatedClientId,
    session: &SessionId,
    id: &PermissionId,
) -> TestResult {
    let intruder_client = AuthenticatedClientId::new("client-intruder").ok_or("client")?;
    let wrong_principal = PermissionOwner {
        subject: "human-intruder",
        client,
    };
    let wrong_client = PermissionOwner {
        subject: "human-owner",
        client: &intruder_client,
    };
    assert!(
        matches!(
            state.get(store, &wrong_principal, session, id),
            Err(PermissionHttpError::WrongPrincipal(found)) if found == *id
        ),
        "wrong principal must be refused"
    );
    assert!(
        matches!(
            state.get(store, &wrong_client, session, id),
            Err(PermissionHttpError::WrongClient(found)) if found == *id
        ),
        "wrong client must be refused"
    );
    Ok(())
}

fn assert_reject_cascade_and_second_answer_refused(
    state: &mut PermissionHttpState,
    store: &mut EventStore,
    owner: &PermissionOwner<'_>,
    session: &SessionId,
    id: &PermissionId,
    suspended: &PermissionId,
) -> TestResult {
    let mut cascade = Some(decision("cascade")?);
    assert_eq!(
        state.reply(
            store,
            PermissionReplyCommand {
                owner: owner.clone(),
                session,
                id,
                reply: PermissionHttpReply::Reject,
                project: None,
                created_ms: 21,
                decision: decision("first")?,
            },
            || {
                cascade.take().ok_or_else(|| {
                    PermissionHttpError::Identity("unexpected extra decision mint".to_owned())
                })
            },
        )?,
        CasOutcome::Applied
    );
    assert_eq!(
        state.reply(
            store,
            PermissionReplyCommand {
                owner: owner.clone(),
                session,
                id,
                reply: PermissionHttpReply::Once,
                project: None,
                created_ms: 22,
                decision: decision("second")?,
            },
            || Err(PermissionHttpError::Identity(
                "terminal reply must not mint".to_owned()
            )),
        )?,
        CasOutcome::AlreadyTerminal,
        "conflicting terminal reply stays already terminal"
    );
    assert_eq!(
        count_events(store, "permission.replied.2")?,
        2,
        "the primary and suspended sibling settle, while the losing answer appends nothing"
    );
    let sibling_status: String = store.connection().query_row(
        "SELECT status FROM permission_request WHERE id = ?1",
        [suspended.as_str()],
        |row| row.get(0),
    )?;
    assert_eq!(
        sibling_status, "replied",
        "reject must cascade over suspended siblings"
    );
    Ok(())
}

#[test]
fn wrong_principal_wrong_client_and_second_answer_are_refused() -> TestResult {
    let session: SessionId = "ses_refusal".parse()?;
    let id: PermissionId = "per_refusal".parse()?;
    let suspended: PermissionId = "per_suspended_sibling".parse()?;
    let client = AuthenticatedClientId::new("client-owner").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "human-owner",
        client: &client,
    };
    let mut store = store_at(None, &session)?;
    let mut state = PermissionHttpState::default();
    create_basic_ask(
        &mut state,
        &mut store,
        &owner,
        &session,
        BasicAsk {
            event: "evt_askrefusal",
            id: &id,
            action: "read",
            resources: &[],
            created_ms: 20,
        },
    )?;
    create_basic_ask(
        &mut state,
        &mut store,
        &owner,
        &session,
        BasicAsk {
            event: "evt_asksuspended",
            id: &suspended,
            action: "read",
            resources: &[],
            created_ms: 20,
        },
    )?;
    let tx = store.governed_transaction()?;
    tx.execute(
        "UPDATE permission_request SET status = 'suspended', suspended_reason = 'process-loss'
         WHERE id = ?1",
        [suspended.as_str()],
    )?;
    tx.commit()?.discard();

    assert_wrong_owner_refused(&state, &store, &client, &session, &id)?;
    assert_reject_cascade_and_second_answer_refused(
        &mut state, &mut store, &owner, &session, &id, &suspended,
    )
}

#[test]
fn durable_permission_list_converges_after_process_state_is_recreated() -> TestResult {
    let dir = std::env::temp_dir().join(format!(
        "grapt-permission-http-resurrection-{}",
        std::process::id()
    ));
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    std::fs::create_dir_all(&dir)?;
    let db = dir.join("permission.db");
    let session: SessionId = "ses_resurrection".parse()?;
    let id: PermissionId = "per_resurrection".parse()?;
    let client = AuthenticatedClientId::new("client-resurrection").ok_or("client")?;
    let owner = PermissionOwner {
        subject: "human-resurrection",
        client: &client,
    };
    {
        let mut store = store_at(Some(&db), &session)?;
        PermissionHttpState::default().create(
            &mut store,
            &owner,
            &event("evt_askresurrection")?,
            &id,
            &session,
            &agent()?,
            &[],
            &project()?,
            "egress",
            &["example.invalid".to_owned()],
            None,
            None,
            None,
            30,
        )?;
    }
    {
        let store = store_at(Some(&db), &session)?;
        let rebuilt = PermissionHttpState::default();
        let rows = rebuilt.list(&store, &owner, Some(&session))?;
        assert_eq!(
            rows.requests.len(),
            1,
            "durable permission truth must survive process-state reconstruction"
        );
        assert_eq!(rows.requests[0].id, id);
        assert!(matches!(
            rows.requests[0].lifecycle,
            grapt_permission::PermissionHttpLifecycle::Pending
        ));
    }
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[path = "permission_http/call_literals.rs"]
mod call_literals;
#[path = "permission_http/replay_and_saved_rules.rs"]
mod replay_and_saved_rules;
#[path = "permission_http/rule_revocation.rs"]
mod rule_revocation;
#[path = "permission_http/tool_cancellation.rs"]
mod tool_cancellation;
