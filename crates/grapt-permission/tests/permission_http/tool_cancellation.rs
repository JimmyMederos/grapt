#[path = "../../../../test-support/commit_fault.rs"]
mod commit_fault;
use super::*;

struct CancelHarness {
    session: SessionId,
    client: AuthenticatedClientId,
    subject: &'static str,
    store: EventStore,
    state: PermissionHttpState,
    authority: ToolPermissionAuthority,
}

impl CancelHarness {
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
            store,
            state: PermissionHttpState::default(),
            authority: ToolPermissionAuthority::default(),
        })
    }

    fn begin_read(
        &mut self,
        event_id: &str,
        id: &PermissionId,
        layers: &[grapt_permission::preset::Layer],
        resource: &str,
        created_ms: i64,
        approver_attached: bool,
    ) -> Result<PendingToolEffect, Box<dyn std::error::Error>> {
        let owner = PermissionOwner {
            subject: self.subject,
            client: &self.client,
        };
        Ok(self.state.begin_tool(
            &mut self.store,
            &self.authority,
            tool_capability(),
            &owner,
            &event(event_id)?,
            id,
            &self.session,
            &agent()?,
            layers,
            &project()?,
            "read",
            &[resource.to_owned()],
            None,
            None,
            None,
            created_ms,
            None,
            approver_attached,
            false,
            None,
        )?)
    }

    fn reply_once(
        &mut self,
        id: &PermissionId,
        created_ms: i64,
        suffix: &str,
    ) -> Result<grapt_permission::PermissionReplyEffect, Box<dyn std::error::Error>> {
        let owner = PermissionOwner {
            subject: self.subject,
            client: &self.client,
        };
        Ok(self.state.reply(
            &mut self.store,
            PermissionReplyCommand {
                owner,
                session: &self.session,
                id,
                reply: PermissionHttpReply::Once,
                project: None,
                created_ms,
                decision: decision(suffix)?,
            },
            || Err(PermissionHttpError::Identity("no cascade".into())),
        )?)
    }
}

#[tokio::test]
async fn seat01_no_approver_refuses_only_ask_before_durable_admission() -> TestResult {
    use grapt_permission::preset::{Compose, Effect, Layer, LayerName, Rule};
    let mut harness =
        CancelHarness::new("ses_headless_approval", "headless-client", "headless-owner")?;
    for ordinal in 0..=MAX_PENDING_TOOL_PERMISSIONS {
        let id: PermissionId = format!("per_headless_{ordinal}").parse()?;
        let result = harness.begin_read(
            &format!("evt_headless_{ordinal}"),
            &id,
            &[],
            "file",
            0,
            false,
        );
        assert!(
            matches!(
                result
                    .as_ref()
                    .err()
                    .and_then(|err| err.downcast_ref::<PermissionHttpError>()),
                Some(PermissionHttpError::ApprovalUnavailable)
            ),
            "headless Ask was not immediately refused: {result:?}"
        );
    }
    assert_eq!(
        count_events(&harness.store, "permission.asked.2")?,
        0,
        "headless Ask left durable orphans"
    );
    for effect in [Effect::Allow, Effect::Deny] {
        let layers = [Layer {
            name: LayerName::Config,
            compose: Compose::Override,
            floor: false,
            rules: vec![Rule::new("read", "*", effect)],
        }];
        let id: PermissionId = "per_headless_decided".parse()?;
        let result = harness.begin_read("evt_headless_decided", &id, &layers, "file", 0, false);
        if effect == Effect::Deny {
            assert!(
                matches!(
                    result
                        .as_ref()
                        .err()
                        .and_then(|err| err.downcast_ref::<PermissionHttpError>()),
                    Some(PermissionHttpError::Denied { .. })
                ),
                "headless check replaced a denial"
            );
        } else {
            let pending = result?;
            assert!(!pending.awaits_decision());
            assert_eq!(pending.consume_and_run(|_| "ran once").await?, "ran once");
        }
    }
    // Refusals consumed no process-local capacity: attachment can admit now.
    let attached_id: PermissionId = "per_attached".parse()?;
    let pending = harness.begin_read("evt_attached", &attached_id, &[], "file", 1, true)?;
    assert!(pending.awaits_decision());
    Ok(())
}

#[tokio::test]
async fn seat01_disconnect_cancellation_is_durable_and_preserves_prior_decisions() -> TestResult {
    let mut harness = CancelHarness::new(
        "ses_approval_disconnect",
        "approval-client",
        "approval-owner",
    )?;
    for (suffix, replied_first) in [("cancelled", false), ("replied", true)] {
        let id: PermissionId = format!("per_disconnect_{suffix}").parse()?;
        let pending = harness.begin_read(
            &format!("evt_disconnect_ask_{suffix}"),
            &id,
            &[],
            "file",
            0,
            true,
        )?;
        if replied_first {
            let mut reply = harness.reply_once(&id, 1, suffix)?;
            harness
                .authority
                .settle(reply.take_committed().ok_or("reply proof")?)?;
        }
        let owner = PermissionOwner {
            subject: harness.subject,
            client: &harness.client,
        };
        let cancelled = harness.state.cancel_tool_because(
            &mut harness.store,
            &owner,
            &harness.session,
            &id,
            &event(&format!("evt_disconnect_cancel_{suffix}"))?,
            2,
            grapt_permission::CancelReason::ApprovalUnavailable,
        )?;
        assert_eq!(cancelled.is_some(), !replied_first);
        if let Some(committed) = cancelled {
            harness.authority.cancel(committed);
        }
        let ran = std::sync::atomic::AtomicBool::new(false);
        let result = pending
            .consume_and_run(|_| ran.store(true, std::sync::atomic::Ordering::SeqCst))
            .await;
        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), replied_first);
        if replied_first {
            result?;
        } else {
            assert_disconnect_cancelled(&mut harness, &id, suffix, result)?;
        }
    }
    Ok(())
}

fn assert_disconnect_cancelled(
    harness: &mut CancelHarness,
    id: &PermissionId,
    suffix: &str,
    result: Result<(), ToolAuthorizationError>,
) -> TestResult {
    assert!(matches!(
        result,
        Err(ToolAuthorizationError::ApprovalUnavailable(_))
    ));
    let data: String = harness.store.connection().query_row(
        "SELECT data FROM event WHERE id = ?1",
        [format!("evt_disconnect_cancel_{suffix}")],
        |row| row.get(0),
    )?;
    let event = grapt_permission::PermissionEvent::decode(
        "permission.cancelled",
        1,
        &serde_json::from_str(&data)?,
    )?;
    assert!(matches!(
        event,
        Some(grapt_permission::PermissionEvent::Cancelled {
            reason: grapt_permission::CancelReason::ApprovalUnavailable,
            ..
        })
    ));
    let mut late_reply = harness.reply_once(id, 3, "too_late")?;
    assert_eq!(late_reply.outcome(), CasOutcome::AlreadyTerminal);
    assert!(
        late_reply.take_committed().is_none(),
        "reconnect resurrected a cancelled request"
    );
    Ok(())
}

fn request_status(store: &EventStore, id: &PermissionId) -> Result<String, rusqlite::Error> {
    store.connection().query_row(
        "SELECT status FROM permission_request WHERE id = ?1",
        [id.as_str()],
        |row| row.get(0),
    )
}

#[tokio::test]
async fn tool_cancellation_requires_owner_and_commit_then_releases_capacity_without_effect(
) -> TestResult {
    let mut harness =
        CancelHarness::new("ses_tool_cancel", "client-tool-cancel", "human-tool-cancel")?;
    let mut pending = Vec::new();
    for ordinal in 0..MAX_PENDING_TOOL_PERMISSIONS {
        let id: PermissionId = format!("per_cancel_{ordinal}").parse()?;
        let effect = harness.begin_read(
            &format!("evt_cancel_ask_{ordinal}"),
            &id,
            &[],
            "cancel.txt",
            0,
            true,
        )?;
        assert!(effect.awaits_decision());
        pending.push(effect);
    }
    let id: PermissionId = "per_cancel_0".parse()?;
    let cancel_event = event("evt_tool_cancel")?;
    let foreign = PermissionOwner {
        subject: "another-human",
        client: &harness.client,
    };
    assert!(harness
        .state
        .cancel_tool(
            &mut harness.store,
            &foreign,
            &harness.session,
            &id,
            &cancel_event,
            1
        )
        .is_err());
    assert_eq!(request_status(&harness.store, &id)?, "pending");

    let overflow: PermissionId = "per_cancel_overflow".parse()?;
    assert_faulted_cancel_keeps_capacity(&mut harness, &id, &cancel_event, &overflow)?;

    let owner = PermissionOwner {
        subject: harness.subject,
        client: &harness.client,
    };
    let committed = harness
        .state
        .cancel_tool(
            &mut harness.store,
            &owner,
            &harness.session,
            &id,
            &cancel_event,
            4,
        )?
        .ok_or("cancellation omitted its committed proof")?;
    assert_eq!(request_status(&harness.store, &id)?, "cancelled");
    harness.authority.cancel(committed);
    let cancelled = pending
        .remove(0)
        .consume_and_run(|_| panic!("cancelled effect executed"))
        .await;
    assert!(matches!(cancelled, Err(ToolAuthorizationError::Cancelled(found)) if found == id));
    assert!(harness
        .state
        .cancel_tool(
            &mut harness.store,
            &owner,
            &harness.session,
            &id,
            &event("evt_cancel_repeat")?,
            5
        )?
        .is_none());
    let mut late_reply = harness.reply_once(&id, 6, "cancel_late")?;
    assert_eq!(late_reply.outcome(), CasOutcome::AlreadyTerminal);
    assert!(
        late_reply.take_committed().is_none(),
        "late approval resurrected tool authority"
    );

    pending.push(harness.begin_read(
        "evt_cancel_replacement",
        &overflow,
        &[],
        "cancel.txt",
        7,
        true,
    )?);
    assert_eq!(pending.len(), MAX_PENDING_TOOL_PERMISSIONS);
    assert_eq!(
        count_events(&harness.store, "permission.cancelled.1")?,
        1,
        "failed or repeated cancellation appended another terminal"
    );
    Ok(())
}

fn assert_faulted_cancel_keeps_capacity(
    harness: &mut CancelHarness,
    id: &PermissionId,
    cancel_event: &EventId,
    overflow: &PermissionId,
) -> TestResult {
    // Refuse the canonical cancellation commit. No proof can escape
    // a failed transaction and the pending row must remain recoverable.
    let fault = commit_fault::CommitFault::install(
        &mut harness.store,
        rusqlite::hooks::Action::SQLITE_INSERT,
        "event",
        0,
    )?;
    let owner = PermissionOwner {
        subject: harness.subject,
        client: &harness.client,
    };
    assert!(harness
        .state
        .cancel_tool(
            &mut harness.store,
            &owner,
            &harness.session,
            id,
            cancel_event,
            2
        )
        .is_err());
    assert_eq!(request_status(&harness.store, id)?, "pending");
    let result = harness.begin_read("evt_cancel_overflow", overflow, &[], "cancel.txt", 3, true);
    assert!(matches!(
        result
            .as_ref()
            .err()
            .and_then(|err| err.downcast_ref::<PermissionHttpError>()),
        Some(PermissionHttpError::ToolAuthority(
            ToolAuthorizationError::PendingBound(_)
        ))
    ));
    drop(fault);
    Ok(())
}
