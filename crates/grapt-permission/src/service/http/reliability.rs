use super::*;
use crate::{PendingToolEffect, ToolAuthorizationError, ToolPermissionAuthority};
use grapt_types::{AuthenticatedClientId, DecisionNonce, RequestId};
use grapt_types::{
    EffectClass, EgressAuthority, FilesystemAuthority, RealizedEnforcement, ResolvedCapability,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn poll_once<F: std::future::Future>(future: F) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match future.as_mut().poll(&mut context) {
        std::task::Poll::Ready(value) => Some(value),
        std::task::Poll::Pending => None,
    }
}

fn decision(index: usize) -> Result<DecisionIds, PermissionHttpError> {
    Ok(DecisionIds {
        event: format!("evt_hr_reply_{index}")
            .parse()
            .map_err(|error: grapt_types::IdError| {
                PermissionHttpError::Identity(error.to_string())
            })?,
        request: RequestId::new(format!("hr-request-{index}"))
            .ok_or_else(|| PermissionHttpError::Identity("request".into()))?,
        nonce: DecisionNonce::new(format!("hr-nonce-{index}"))
            .ok_or_else(|| PermissionHttpError::Identity("nonce".into()))?,
    })
}

struct Fixture {
    store: EventStore,
    state: PermissionHttpState,
    authority: ToolPermissionAuthority,
    session: SessionId,
    client: AuthenticatedClientId,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let session: SessionId = "ses_hr_siblings".parse()?;
        let mut store = EventStore::open_in_memory()?;
        store.elect_writer(&AggregateId::Session(session.clone()))?;
        PermissionHttpState::initialize(&mut store)?;
        Ok(Self {
            store,
            session,
            state: PermissionHttpState::default(),
            authority: ToolPermissionAuthority::default(),
            client: AuthenticatedClientId::new("hr-client").ok_or("client")?,
        })
    }

    fn ask(
        &mut self,
        index: usize,
        subject: &str,
    ) -> Result<(PermissionId, PendingToolEffect), Box<dyn std::error::Error>> {
        let permission: PermissionId = format!("per_hr_{index}").parse()?;
        let capability = CapabilityId::derive(&ResolvedCapability::new(
            EffectClass::FilesystemRead,
            None,
            FilesystemAuthority::default(),
            EgressAuthority::default(),
            RealizedEnforcement::HarnessOnly,
        ));
        let pending = self.state.begin_tool(
            &mut self.store,
            &self.authority,
            capability,
            &PermissionOwner {
                subject,
                client: &self.client,
            },
            &format!("evt_hr_ask_{index}").parse()?,
            &permission,
            &self.session,
            &AgentId::new("agt_hr".to_owned()).ok_or("agent")?,
            &[],
            &ProjectId::new("prj_hr").ok_or("project")?,
            "read",
            &["file".into()],
            None,
            None,
            None,
            0,
            None,
            true,
            false,
            None,
        )?;
        Ok((permission, pending))
    }

    fn reply(
        &mut self,
        permission: &PermissionId,
        choice: PermissionHttpReply,
        index: usize,
    ) -> Result<PermissionReplyEffect, PermissionHttpError> {
        let mut sibling = index + 100;
        self.state.reply_tools(
            &mut self.store,
            &self.authority,
            PermissionReplyCommand {
                owner: PermissionOwner {
                    subject: "human",
                    client: &self.client,
                },
                session: &self.session,
                id: permission,
                reply: choice,
                project: None,
                created_ms: 1,
                decision: decision(index)?,
            },
            Some("keep\nit"),
            || {
                sibling += 1;
                decision(sibling)
            },
        )
    }
}

#[tokio::test]
async fn hr_p01_cascade_wakes_every_committed_waiter_and_frees_capacity() -> TestResult {
    let mut fixture = Fixture::new()?;
    let mut pending = Vec::new();
    for index in 0..crate::MAX_PENDING_TOOL_PERMISSIONS {
        pending.push(fixture.ask(index, "human")?);
    }
    let primary = pending.first().ok_or("missing primary")?.0.clone();
    assert_eq!(
        fixture
            .reply(&primary, PermissionHttpReply::Reject, 0)?
            .outcome(),
        CasOutcome::Applied
    );
    for (id, waiter) in pending {
        let mut effect = 0;
        // An omitted notification fails immediately, rather than hanging the gate.
        let result = poll_once(waiter.consume_and_run(|_| effect += 1))
            .ok_or("committed rejection left an authorization waiter pending")?;
        let reason = if id == primary {
            "keep it"
        } else {
            "rejected with another request: keep it"
        };
        assert!(
            matches!(result, Err(ToolAuthorizationError::Rejected(rejected, Some(said))) if rejected == id && said == reason)
        );
        assert_eq!(effect, 0);
    }
    let terminals: i64 = fixture.store.connection().query_row(
        "SELECT COUNT(*) FROM permission_request WHERE status = 'replied' AND reply = 'reject'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(terminals, 64);
    let (next, waiter) = fixture.ask(64, "human")?;
    assert_eq!(
        fixture
            .reply(&next, PermissionHttpReply::Once, 1)?
            .outcome(),
        CasOutcome::Applied
    );
    assert!(waiter.consume_and_run(|_| ()).await.is_ok());
    Ok(())
}

#[tokio::test]
async fn hr_p02_late_grant_cannot_resurrect_sibling_or_reject_foreign_owner() -> TestResult {
    let mut fixture = Fixture::new()?;
    let (primary, first) = fixture.ask(0, "human")?;
    let (sibling, second) = fixture.ask(1, "human")?;
    let (foreign, other) = fixture.ask(2, "another-human")?;
    fixture.reply(&primary, PermissionHttpReply::Reject, 0)?;
    assert_eq!(
        fixture
            .reply(&sibling, PermissionHttpReply::Once, 1)?
            .outcome(),
        CasOutcome::AlreadyTerminal
    );
    assert!(matches!(
        poll_once(first.consume_and_run(|_| ())),
        Some(Err(ToolAuthorizationError::Rejected(_, Some(_))))
    ));
    assert!(matches!(
        poll_once(second.consume_and_run(|_| ())),
        Some(Err(ToolAuthorizationError::Rejected(_, Some(_))))
    ));
    assert_eq!(
        fixture.authority.pending_in(&fixture.session),
        vec![foreign]
    );
    assert!(poll_once(other.consume_and_run(|_| ())).is_none());
    Ok(())
}

#[tokio::test]
async fn hr_p01_failed_cascade_transaction_notifies_nobody() -> TestResult {
    let mut fixture = Fixture::new()?;
    let (primary, first) = fixture.ask(0, "human")?;
    let (_, second) = fixture.ask(1, "human")?;
    let result = fixture.state.reply_tools(
        &mut fixture.store,
        &fixture.authority,
        PermissionReplyCommand {
            owner: PermissionOwner {
                subject: "human",
                client: &fixture.client,
            },
            session: &fixture.session,
            id: &primary,
            reply: PermissionHttpReply::Reject,
            project: None,
            created_ms: 1,
            decision: decision(0)?,
        },
        None,
        || {
            Err(PermissionHttpError::Identity(
                "injected cascade failure".into(),
            ))
        },
    );
    assert!(matches!(result, Err(PermissionHttpError::Identity(_))));
    assert_eq!(fixture.authority.pending_in(&fixture.session).len(), 2);
    let terminals: i64 = fixture.store.connection().query_row(
        "SELECT COUNT(*) FROM permission_request WHERE status = 'replied'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        terminals, 0,
        "failed transaction published a primary rejection"
    );
    fixture.reply(&primary, PermissionHttpReply::Reject, 0)?;
    for waiter in [first, second] {
        assert!(matches!(
            poll_once(waiter.consume_and_run(|_| ())),
            Some(Err(ToolAuthorizationError::Rejected(_, Some(_))))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn hr_p02_grant_committed_before_reject_runs_exactly_once() -> TestResult {
    let mut fixture = Fixture::new()?;
    let (primary, first) = fixture.ask(0, "human")?;
    let (sibling, second) = fixture.ask(1, "human")?;
    fixture.reply(&sibling, PermissionHttpReply::Once, 0)?;
    fixture.reply(&primary, PermissionHttpReply::Reject, 1)?;
    assert!(matches!(
        poll_once(first.consume_and_run(|_| ())),
        Some(Err(ToolAuthorizationError::Rejected(_, Some(_))))
    ));
    let mut effects = 0;
    second.consume_and_run(|_| effects += 1).await?;
    assert_eq!(effects, 1);
    assert_eq!(
        fixture
            .reply(&sibling, PermissionHttpReply::Once, 2)?
            .outcome(),
        CasOutcome::AlreadyTerminal
    );
    assert!(fixture.authority.pending_in(&fixture.session).is_empty());
    Ok(())
}

#[tokio::test]
async fn hr_p02_cancelled_sibling_stays_cancelled_when_primary_is_rejected() -> TestResult {
    let mut fixture = Fixture::new()?;
    let (primary, first) = fixture.ask(0, "human")?;
    let (sibling, second) = fixture.ask(1, "human")?;
    let committed = fixture
        .state
        .cancel_tool(
            &mut fixture.store,
            &PermissionOwner {
                subject: "human",
                client: &fixture.client,
            },
            &fixture.session,
            &sibling,
            &"evt_hr_cancel".parse()?,
            1,
        )?
        .ok_or("missing committed cancellation")?;
    fixture.authority.cancel(committed);
    fixture.reply(&primary, PermissionHttpReply::Reject, 0)?;
    assert!(matches!(
        poll_once(first.consume_and_run(|_| ())),
        Some(Err(ToolAuthorizationError::Rejected(_, Some(_))))
    ));
    assert!(matches!(
        poll_once(second.consume_and_run(|_| ())),
        Some(Err(ToolAuthorizationError::Cancelled(_)))
    ));
    assert_eq!(
        fixture
            .reply(&sibling, PermissionHttpReply::Once, 1)?
            .outcome(),
        CasOutcome::AlreadyTerminal
    );
    let status: String = fixture.store.connection().query_row(
        "SELECT status FROM permission_request WHERE id = ?1",
        [sibling.as_str()],
        |row| row.get(0),
    )?;
    assert_eq!(status, "cancelled");
    assert!(fixture.authority.pending_in(&fixture.session).is_empty());
    Ok(())
}

#[tokio::test]
async fn hr_a_tool_ask_row_carries_the_tool_name_it_was_asked_with() -> TestResult {
    let mut fixture = Fixture::new()?;
    let (id, _waiter) = fixture.ask(0, "human")?;
    let metadata_json: String = fixture.store.connection().query_row(
        "SELECT h.metadata_json
           FROM permission_request p
           JOIN permission_http_request h ON h.id = p.id
          WHERE p.id = ?1",
        [id.as_str()],
        |row| row.get(0),
    )?;
    let metadata: serde_json::Value = serde_json::from_str(&metadata_json)?;
    assert_eq!(
        metadata.get("tool"),
        Some(&serde_json::json!("read")),
        "the stored ask row must name the tool that asked"
    );
    assert_eq!(metadata["consequences"], serde_json::Value::Null);
    Ok(())
}

impl Fixture {
    /// A client's direct ask, as the permission route records it.
    fn direct(
        &mut self,
        index: usize,
    ) -> Result<PermissionCreateEffect, Box<dyn std::error::Error>> {
        // A transport retry gets a fresh event id even for the same ask.
        let event = format!("evt_hr_direct_{index}_{}", self.open_requests()?).parse()?;
        Ok(self.state.create(
            &mut self.store,
            &PermissionOwner {
                subject: "human",
                client: &self.client,
            },
            &event,
            &format!("per_hr_direct_{index}").parse()?,
            &self.session,
            &AgentId::new("agt_hr".to_owned()).ok_or("agent")?,
            &[],
            &ProjectId::new("prj_hr").ok_or("project")?,
            "read",
            &["file".into()],
            None,
            None,
            None,
            0,
        )?)
    }

    fn open_requests(&self) -> Result<i64, rusqlite::Error> {
        self.store.connection().query_row(
            "SELECT COUNT(*) FROM permission_request
             WHERE status IN ('open', 'pending', 'suspended')",
            [],
            |row| row.get(0),
        )
    }
}

#[test]
fn hr_the_write_admits_no_ask_the_session_snapshot_could_not_carry() -> TestResult {
    let mut fixture = Fixture::new()?;
    for index in 0..MAX_HTTP_PERMISSION_ROWS {
        assert_eq!(fixture.direct(index)?, PermissionCreateEffect::Ask);
    }
    // An exact retry of a recorded ask is not a new request.
    assert_eq!(fixture.direct(0)?, PermissionCreateEffect::Ask);
    let asks: i64 = fixture.store.connection().query_row(
        "SELECT COUNT(*) FROM event WHERE type LIKE 'permission.asked%'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(usize::try_from(asks)?, MAX_HTTP_PERMISSION_ROWS);
    let refused = fixture.direct(MAX_HTTP_PERMISSION_ROWS);
    let Err(refused) = refused else {
        return Err("the ask past the snapshot bound was admitted".into());
    };
    assert!(
        matches!(
            refused.downcast_ref::<PermissionHttpError>(),
            Some(PermissionHttpError::PendingBound { max, .. }) if *max == MAX_HTTP_PERMISSION_ROWS
        ),
        "{refused}"
    );
    let owner = PermissionOwner {
        subject: "human",
        client: &fixture.client,
    };
    let page = PermissionHttpState::list_from(&fixture.store, &owner, Some(&fixture.session))?;
    assert_eq!(page.requests.len(), MAX_HTTP_PERMISSION_ROWS);
    assert!(
        !page.has_more,
        "the snapshot read would refuse this session"
    );
    Ok(())
}

#[test]
fn hr_requests_a_previous_process_left_open_are_cancelled_never_granted() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.direct(0)?;
    let tx = fixture.store.governed_transaction()?;
    tx.execute_batch(
        "UPDATE permission_request SET status='open';
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<64)
         INSERT INTO permission_request(id,session_id,action,status)
         SELECT 'per_bad_' || i, x'ff', 'read', 'pending' FROM n;
         INSERT INTO permission_request(id,session_id,action,status)
         VALUES (x'ff','ses_hr_siblings','read','open'), ('per_bad_text','bad','read','pending');",
    )?;
    tx.commit()?.discard();
    fixture.direct(1)?;
    // A restart holds no writer and no client of the asking process.
    fixture
        .store
        .release_held_writer(&AggregateId::Session(fixture.session.clone()));
    let mut minted = 0;
    let mut mint = || {
        minted += 1;
        format!("evt_hr_abandoned_{minted}")
            .parse()
            .map_err(|error: grapt_types::IdError| PermissionHttpError::Identity(error.to_string()))
    };
    let (cancelled, skipped) =
        PermissionHttpState::cancel_abandoned(&mut fixture.store, &mut mint, 5)?;
    assert_eq!((cancelled, skipped.len()), (2, 66));
    assert_eq!(fixture.open_requests()?, 66);
    let legacy: String = fixture.store.connection().query_row(
        "SELECT status FROM permission_request WHERE id='per_hr_direct_0'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(legacy, "cancelled");
    let settled: i64 = fixture.store.connection().query_row(
        "SELECT COUNT(*) FROM event WHERE type LIKE 'permission.cancelled%'
         AND json_extract(data, '$.reason') = 'approval-unavailable'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(settled, 2);
    let replied: i64 = fixture.store.connection().query_row(
        "SELECT COUNT(*) FROM event WHERE type LIKE 'permission.replied%'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(replied, 0, "cancellation recorded an approval");
    let (again, _) = PermissionHttpState::cancel_abandoned(&mut fixture.store, &mut mint, 6)?;
    assert_eq!(again, 0);
    Ok(())
}

fn begin_in_turn(
    f: &mut Fixture,
    layers: &[crate::preset::Layer],
    idx: usize,
    action: &str,
    resource: &str,
    after: bool,
) -> Result<PendingToolEffect, Box<dyn std::error::Error>> {
    let cap = CapabilityId::derive(&ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::default(),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    ));
    let src = PermissionHttpSource::Tool {
        message_id: "msg_1".into(),
        call_id: format!("c_{idx}"),
    };
    Ok(f.state.begin_tool(
        &mut f.store,
        &f.authority,
        cap,
        &PermissionOwner {
            subject: "human",
            client: &f.client,
        },
        &format!("evt_rt_{idx}").parse()?,
        &format!("per_rt_{idx}").parse()?,
        &f.session,
        &AgentId::new("agt_hr").ok_or("a")?,
        layers,
        &ProjectId::new("prj_hr").ok_or("p")?,
        action,
        &[resource.into()],
        None,
        None,
        Some(&src),
        idx as i64,
        None,
        true,
        after,
        None,
    )?)
}

#[test]
fn turn_rejection_escalates_remembered_msys_and_rowid_scan() -> TestResult {
    use PermissionCreateEffect::{Allow, Ask};
    let (mut f, prj) = (Fixture::new()?, ProjectId::new("prj_hr").ok_or("p")?);
    let layers = [
        crate::preset::Layer::owner(),
        crate::preset::Layer::preset(crate::preset::Preset::Maintainer),
    ];
    let (ma, ms) = (crate::SANDBOX_MSYS_ACTION, crate::SANDBOX_MSYS_SESSION);
    for (act, res) in [
        ("fs.modify", "build/a.tar"),
        ("shell", "rmdir build"),
        (ma, ms),
    ] {
        f.state
            .session_approvals
            .push((f.session.clone(), act.into(), vec![res.into()]));
    }
    assert!(begin_in_turn(&mut f, &layers, 1, "shell", "rm -rf build", false)?.awaits_decision());
    f.reply(&"per_rt_1".parse()?, PermissionHttpReply::Reject, 1)?;
    let rowid: i64 = f.store.connection().query_row(
        "SELECT rowid FROM event WHERE aggregate_id = ?1 AND type = 'permission.replied.2' LIMIT 1",
        [f.session.as_str()],
        |r| r.get(0),
    )?;
    assert_eq!(
        PermissionHttpState::rejected_tool_sessions_after_rowid(&f.store, rowid - 1)?,
        Some(vec![f.session.clone()])
    );
    assert_eq!(
        PermissionHttpState::rejected_tool_sessions_after_rowid(&f.store, rowid)?,
        Some(Vec::new())
    );
    for (a, r, esc, exp) in [
        ("fs.modify", "build/a.tar", true, Ask),
        ("shell", "rmdir build", true, Ask),
        (ma, ms, true, Ask),
        ("read", "build/a.tar", true, Allow),
        ("fs.modify", "build/a.tar", false, Allow),
        (ma, ms, false, Allow),
    ] {
        assert_eq!(
            f.state.preview_tool(
                &f.store,
                &f.session,
                &layers,
                &prj,
                a,
                &[r.into()],
                None,
                esc,
                None,
            )?,
            exp,
            "{a}"
        );
    }
    assert!(begin_in_turn(&mut f, &layers, 2, "fs.modify", "build/a.tar", true)?.awaits_decision());
    let (_, meta) = f.state.evaluate_tool_consequences(
        &f.store,
        &f.session,
        &layers,
        &prj,
        "fs.modify",
        &["build/a.tar".into()],
        None,
        None,
        None,
        true,
        None,
    )?;
    assert_eq!(meta["policy"]["afterRejection"], serde_json::json!(true));
    Ok(())
}

#[test]
fn rejected_tool_scan_fails_closed_on_corrupt_null_and_v1_rows_and_skips_direct_asks() -> TestResult
{
    let db = std::env::temp_dir().join(format!("grapt_perm_scan_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&db);
    let mut store = EventStore::open(&db, "test")?;
    PermissionHttpState::initialize(&mut store)?;
    drop(store);
    let raw = rusqlite::Connection::open(&db)?;
    raw.execute("INSERT INTO permission_request VALUES ('per_dir','ses_dir','shell','replied',NULL,'reject')", [])?;
    raw.execute("INSERT INTO permission_http_request VALUES ('per_dir','agt','prj','[]',NULL,NULL,NULL,'u','c')", [])?;
    let (r1, r2) = ("permission.replied.1", "permission.replied.2");
    for (id, ses, kind, data) in [
        (
            "e1",
            "ses_dir",
            r2,
            r#"{"requestID":"per_dir","reply":"reject"}"#,
        ),
        (
            "e2",
            "ses_v1",
            r1,
            r#"{"requestID":"per_v1","reply":"reject"}"#,
        ),
        (
            "e3",
            "ses_null",
            r2,
            r#"{"requestID":"per_dir","reply":null}"#,
        ),
        ("e4", "ses_bad", r2, "{not-json"),
        (
            "e5",
            "ses_once",
            r2,
            r#"{"requestID":"per_v1","reply":"once"}"#,
        ),
    ] {
        raw.execute("INSERT INTO event_sequence (aggregate_family, aggregate_id, seq) VALUES ('session', ?1, 1)", [ses])?;
        raw.execute("INSERT INTO event (id, aggregate_family, aggregate_id, seq, created, type, data, writer_epoch) VALUES (?1,'session',?2,1,1,?3,?4,1)", rusqlite::params![id, ses, kind, data])?;
    }
    drop(raw);
    let store = EventStore::open(&db, "test")?;
    let sql = format!(
        "EXPLAIN QUERY PLAN {}",
        super::consequences::REJECTED_TOOL_SESSIONS_SQL
    );
    let plan = store
        .connection()
        .prepare(&sql)?
        .query_map(rusqlite::params![0i64, 16_384i64], |r| {
            r.get::<_, String>(3)
        })?
        .collect::<Result<Vec<_>, _>>()?
        .join(
            "
",
        );
    assert!(
        plan.contains("INTEGER PRIMARY KEY (rowid>?)") && !plan.contains("event_aggregate_seq_idx"),
        "{plan}"
    );
    let found =
        PermissionHttpState::rejected_tool_sessions_after_rowid(&store, 0)?.ok_or("sessions")?;
    assert_eq!(
        found.iter().map(SessionId::as_str).collect::<Vec<_>>(),
        vec!["ses_v1", "ses_null", "ses_bad"]
    );
    drop(store);
    let _ = std::fs::remove_file(&db);
    Ok(())
}

#[test]
fn a_rejection_reason_is_one_bounded_readable_line() {
    use super::reply::rejection_reason;
    assert_eq!(rejection_reason(" \u{1b}\n"), None);
    let reason = rejection_reason(&"why\u{1b}[2J\nnot ".repeat(1000)).unwrap_or_default();
    assert!(
        reason.starts_with("why [2J not why") && reason.len() <= 1100,
        "{reason}"
    );
    assert!(!reason.contains(char::is_control));
}
