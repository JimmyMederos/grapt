// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: bounded inbox mail without execution wake.

use super::*;

pub(super) use grapt_extensions::tool_names::SEND_MESSAGE_TOOL;
pub(super) const SEND_MESSAGE_DESCRIPTION: &str = "Send text (nonblank, ≤ 64 KiB) to a known family agent_id. Quoted delivery at a safe Step; idle agents stay idle.";

tool_arguments! {
    pub(super) struct SendMessageArguments => SEND_MESSAGE_TOOL {
        required target: NonEmptyString,
        required message: NonEmptyString,
    }
}

pub(super) fn prepare(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, AgentMessageInputError> {
    let args: SendMessageArguments = decode_tool_input(input)?;
    if args.target.as_str().len() > 512
        || args.message.as_str().trim().is_empty()
        || args.message.as_str().len() > grapt_store::event::agent_message::MAX_TEXT_BYTES
    {
        return Err(AgentMessageInputError::Bounds);
    }
    let target: SessionId = args
        .target
        .into_inner()
        .parse()
        .map_err(AgentMessageInputError::InvalidAddress)?;
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        action: SEND_MESSAGE_TOOL.into(),
        resource: format!("{}: {}", target.as_str(), args.message.as_str()),
        target: EffectTarget::AgentMessage {
            target,
            text: args.message.into_inner(),
        },
    })
}

pub(super) async fn run(
    seam: &crate::application::tool_seam::ChildSeam,
    sender: &SessionId,
    target: &SessionId,
    call: &ToolCallId,
    text: &str,
    cancellation: &ToolCancellation,
) -> Result<Vec<u8>, mcp_call::EffectFailure> {
    let application = seam
        .get()
        .ok_or("the agent execution seam was never bound")?
        .upgrade()
        .ok_or("the application is gone; agent mail is unavailable")?;
    let sender = sender.clone();
    let target = target.clone();
    let call = call.clone();
    let text = text.to_owned();
    let (liveness, _live) = tokio::sync::oneshot::channel::<()>();
    let cancellation = cancellation.clone();
    tokio::task::spawn_blocking(move || {
        let cancelled = move || liveness.is_closed() || cancellation.cancelled_by().is_some();
        if cancelled() {
            return Err("agent message cancelled before admission".into());
        }
        let gateway = application.inbox_gateway();
        let source = sender.clone();
        let recipient = target.clone();
        gateway
            .exclusive_blocking(move |inbox| {
                grapt_session::subagent::service::authorize_message_on(
                    inbox.store(),
                    &source,
                    &recipient,
                )
            })
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        application.get_record(&target).map_err(String::from)?;
        application
            .ensure_session_writer(&target)
            .map_err(String::from)?;
        let activity = application.coordination.agent_activity.clone();
        let created_ms = application.clock.now().as_millis();
        gateway
            .exclusive_blocking(move |inbox| {
                let receipt = grapt_session::subagent::service::send_message_unless_cancelled_on(
                    inbox.store_mut(),
                    &grapt_session::subagent::AgentMessageRequest {
                        sender: &sender,
                        target: &target,
                        call: &call,
                        text: &text,
                        created_ms,
                    },
                    cancelled,
                )
                .map_err(|error| error.to_string())?;
                // The advisory releases a waiting tool; only the inbox fact owns the mail.
                activity.send_replace(());
                serde_json::to_vec(&serde_json::json!({"agent_id":target.as_str(),
                    "message_id":receipt.input.as_str(), "queued":true}))
                .map_err(|error| {
                    mcp_call::EffectFailure::new(
                        ToolFailureReason::EffectUnknown,
                        format!(
                            "agent message queued but its receipt could not be encoded: {error}"
                        ),
                    )
                })
            })
            .map_err(|error| {
                let reason = if error.nothing_committed() {
                    ToolFailureReason::EffectFailed
                } else {
                    ToolFailureReason::EffectUnknown
                };
                mcp_call::EffectFailure::new(reason, error.to_string())
            })?
    })
    .await
    .map_err(|error| {
        mcp_call::EffectFailure::new(
            ToolFailureReason::EffectUnknown,
            format!("agent message writer task failed: {error}"),
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_store::{AggregateId, AppendInput, EventStore};
    use grapt_types::timing::{TimingObserver, TimingSample};
    use grapt_types::{EventId, EventVersion, InterruptionSource, ProjectId, Timestamp};
    use std::time::Duration;

    #[test]
    fn message_arguments_are_bounded_and_cannot_claim_another_sender() -> Result<(), String> {
        for raw in [
            serde_json::json!({"target":"ses_child", "message":" "}),
            serde_json::json!({"target":"other", "message":"hello"}),
            serde_json::json!({"target":"ses_child", "message":"hello", "sender":"ses_forged"}),
            serde_json::json!({"target":"ses_child", "message":"x".repeat(65537)}),
        ] {
            let input = BoundedToolInput::new(raw.to_string().into_bytes())
                .map_err(|error| error.to_string())?;
            assert!(prepare(Path::new("/tmp"), &input).is_err());
        }
        let input = BoundedToolInput::new(br#"{"target":"ses_child","message":"hello"}"#.to_vec())
            .map_err(|error| error.to_string())?;
        assert!(prepare(Path::new("/tmp"), &input).is_ok());
        Ok(())
    }

    #[derive(Debug, Default)]
    struct WriteAdmission(tokio::sync::Notify);

    impl TimingObserver for WriteAdmission {
        fn now(&self) -> Timestamp {
            self.0.notify_one();
            Timestamp::from_millis(0)
        }

        fn record(&self, _: TimingSample) {}
    }

    #[test]
    fn stopping_send_during_sqlite_write_admission_leaves_no_durable_mail(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for signal_cancellation in [false, true] {
            assert_stopped_send_leaves_no_mail(signal_cancellation)?;
        }
        Ok(())
    }

    fn assert_stopped_send_leaves_no_mail(
        signal_cancellation: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("mail.sqlite3");
        let store = EventStore::open(&path, "mail-fixture")?;
        let mut competitor = EventStore::open_as(&path, "mail-fixture", store.owner())?;
        let (app, _driver) = crate::application::test_provider::open(
            root.path(),
            store,
            &crate::production::tests::projection_target()?,
            crate::application::event_hub()?,
            crate::plugin_runtime::PluginRuntime::empty(),
        )?;
        let session = app.create_session_record(&grapt_session::SessionSeed::new(
            ProjectId::new("prj_mail").ok_or("project")?,
            root.path().to_str().ok_or("fixture path")?.to_owned(),
            "mail fixture",
        )?)?;
        let call = ToolCallId::new("call_mail").ok_or("tool call")?;
        let entered = seed_send_manifest(&app, session.clone(), call.clone())?;
        let seam = crate::application::tool_seam::ChildSeam::new();
        seam.bind_application(Arc::downgrade(&app))
            .map_err(|_| "seam already set")?;
        let (cancel, cancellation) = ToolCancellation::channel();
        let lock = competitor.governed_transaction()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut send = Box::pin(run(
            &seam,
            &session,
            &session,
            &call,
            "queued mail",
            &cancellation,
        ));
        let waiting = runtime.block_on(async {
            tokio::select! {
                () = entered.0.notified() => Ok(()),
                result = &mut send => Err(format!("send returned before write admission: {:?}", result.map_err(|error| error.detail))),
                () = tokio::time::sleep(Duration::from_secs(3)) => Err("send never reached write admission".into()),
            }
        });
        let cancelled_send = if signal_cancellation {
            cancel.send_replace(Some(InterruptionSource::User));
            Some(send)
        } else {
            drop(send);
            None
        };
        drop(lock);
        if let Some(send) = cancelled_send {
            let result = runtime
                .block_on(async { tokio::time::timeout(Duration::from_secs(3), send).await })?;
            assert!(matches!(result, Err(error)
                if error.reason == ToolFailureReason::EffectFailed
                    && error.detail.contains("cancelled before admission")));
        }
        drop(runtime);
        waiting?;
        let reader = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let count: i64 = reader.query_row(
            "SELECT COUNT(*) FROM event WHERE aggregate_id = ?1 AND type = 'session.input.admitted.1'
                AND json_extract(data, '$.input.type') = 'agent-message'",
            [session.as_str()], |row| row.get(0),
        )?;
        assert_eq!(count, 0, "stopped send admitted durable mail");
        Ok(())
    }

    fn seed_send_manifest(
        app: &crate::application::ServerApplication,
        session: SessionId,
        call: ToolCallId,
    ) -> Result<Arc<WriteAdmission>, Box<dyn std::error::Error>> {
        let entered = Arc::new(WriteAdmission::default());
        let observer = Arc::clone(&entered);
        app.inbox_gateway()
            .exclusive_blocking(
                move |inbox| -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                    let store = inbox.store_mut();
                    let aggregate = AggregateId::Session(session.clone());
                    let writer = store.fencing_token(&aggregate)?;
                    let data = serde_json::json!({
                        "sessionID": session.as_str(),
                        "assistantMessageID": "msg_mail",
                        "callID": call.as_str(),
                        "name": SEND_MESSAGE_TOOL,
                    });
                    let (_, notices) = store.append(
                        AppendInput {
                            id: &"evt_mail_manifest".parse::<EventId>()?,
                            aggregate,
                            writer,
                            kind_name: "session.tool.input.started",
                            version: EventVersion::new(1).ok_or("event version")?,
                            created_ms: 1,
                            data: &data,
                        },
                        &mut [],
                    )?;
                    notices.discard();
                    store.install_timing_observer(observer);
                    Ok(())
                },
            )?
            .map_err(|error| error.to_string())?;
        Ok(entered)
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum AgentMessageInputError {
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("agent target must fit within 512 bytes and message must contain text within 64 KiB")]
    Bounds,
    #[error("invalid agent address: {0}")]
    InvalidAddress(#[source] <SessionId as std::str::FromStr>::Err),
}
