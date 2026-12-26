//! Fixtures for the continuation tests: a promoted input and an empty
//! durable continuation over scratch storage.
use super::*;

/// Run `work` on `gateway`'s writer thread and wait for it.
#[cfg(test)]
pub(crate) fn on_test_writer<R: Send + 'static>(
    gateway: &InboxGateway,
    work: impl FnOnce(&mut grapt_session::inbox::LentInbox<'_>) -> R + Send + 'static,
) -> Result<R, String> {
    crate::application::read_projection::blocking(|| gateway.exclusive_blocking(work))
        .map_err(|error| error.to_string())
}

#[cfg(test)]
pub(crate) fn promote_test_input(
    gateway: &InboxGateway,
    session: &SessionId,
    input: &MessageId,
    text: &str,
) -> Result<(), String> {
    let admitted: grapt_types::EventId = format!("evt_admit_{}", input.as_str())
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    let promoted: grapt_types::EventId = format!("evt_promote_{}", input.as_str())
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    let (session, input, text) = (session.clone(), input.clone(), text.to_owned());
    on_test_writer(gateway, move |inbox| {
        inbox
            .admit(grapt_session::inbox::AdmitRequest {
                event_id: &admitted,
                session: &session,
                input: &input,
                text: &text,
                delivery: grapt_types::DeliveryMode::Queue,
                resume: true,
                created_ms: 1234,
            })
            .map_err(|error| error.to_string())?;
        let result = inbox
            .promote_next(
                &session,
                grapt_session::inbox::PromoteScope::InputAtIdle,
                &mut || promoted.clone(),
                1234,
            )
            .map_err(|error| error.to_string())?;
        if result.is_none() {
            return Err("fixture input was not promoted".to_owned());
        }
        Ok(())
    })?
}

#[cfg(test)]
#[derive(Debug)]
struct TestClock;

#[cfg(test)]
impl grapt_types::ClockAuthority for TestClock {
    fn now(&self) -> grapt_types::Timestamp {
        grapt_types::Timestamp::from_millis(1_788_220_800_000)
    }
}

#[cfg(test)]
pub(crate) struct TestContinuationScratch {
    root: std::path::PathBuf,
    _gateway: crate::application::test_gateway::TestGateway,
}

#[cfg(test)]
impl std::fmt::Debug for TestContinuationScratch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("TestContinuationScratch")
            .field(&self.root)
            .finish()
    }
}

#[cfg(test)]
impl Drop for TestContinuationScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[cfg(test)]
impl DurableContinuation {
    /// This continuation after an earlier input's compaction made no progress:
    /// its next request is the trimmed recovery request.
    pub(crate) fn after_no_progress_for_test(self) -> Result<Self, String> {
        let registry = compaction_recovery::Registry::default();
        let earlier = "msg_d2a_no_progress"
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        compaction_recovery::Session::new(registry.clone(), self.session.clone(), earlier)
            .failed(compaction_recovery::Cause::NoProgress);
        Ok(self.with_compaction_recovery(registry))
    }

    pub(crate) fn empty_for_test(label: &str) -> Result<(Self, TestContinuationScratch), String> {
        Self::with_prompt_for_test(label, "hello")
    }

    pub(crate) fn with_prompt_for_test(
        label: &str,
        prompt: &str,
    ) -> Result<(Self, TestContinuationScratch), String> {
        Self::with_prompts_for_test(label, &[], prompt)
    }

    /// A continuation whose `earlier` inputs were promoted, unanswered,
    /// before the current `prompt`.
    pub(crate) fn with_prompts_for_test(
        label: &str,
        earlier: &[&str],
        prompt: &str,
    ) -> Result<(Self, TestContinuationScratch), String> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use grapt_store::AggregateId;

        static ORDINAL: AtomicUsize = AtomicUsize::new(0);

        let ordinal = ORDINAL.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "grapt-d2a-continuation-{}-{label}-{ordinal}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let session = "ses_d2a_plan"
            .parse::<SessionId>()
            .map_err(|error| error.to_string())?;
        let input = "msg_d2a_plan"
            .parse::<MessageId>()
            .map_err(|error| error.to_string())?;
        let mut store = EventStore::open_in_memory().map_err(|error| error.to_string())?;
        store
            .elect_writer(&AggregateId::Session(session.clone()))
            .map_err(|error| error.to_string())?;
        let fixture = crate::application::test_gateway::TestGateway::start(store)?;
        let gateway = fixture.gateway();
        let artifacts = Arc::new(
            FilesystemArtifactStore::open(
                root.join("artifacts"),
                b"d2a-continuation-test-key".to_vec(),
                Box::new(TestClock),
            )
            .map_err(|error| error.to_string())?,
        );
        for (ordinal, text) in earlier.iter().enumerate() {
            let earlier = format!("msg_d2a_earlier{ordinal}")
                .parse::<MessageId>()
                .map_err(|error| error.to_string())?;
            promote_test_input(&gateway, &session, &earlier, text)?;
        }
        promote_test_input(&gateway, &session, &input, prompt)?;
        let scratch = TestContinuationScratch {
            root,
            _gateway: fixture,
        };
        Ok((Self::new(gateway, artifacts, session, input), scratch))
    }
}

#[cfg(test)]
impl DurableContinuation {
    pub(crate) fn reopen_for_test(&self) -> Self {
        Self {
            snapshots: self.gateway.snapshot_source(),
            gateway: self.gateway.clone(),
            artifacts: self.artifacts.clone(),
            session: self.session.clone(),
            input: self.input.clone(),
            redeemer: Arc::default(),
            selected: Arc::default(),
            compatible_reasoning: Arc::new(Mutex::new(Default::default())),
            lens_diagnostics: Arc::new(grapt_engine::tool_lens::LensDiagnostics::default()),
            recovery: None,
            coverage: None,
            background: None,
            summary_floor: None,
            live_body_limits: None,
        }
    }

    pub(crate) fn on_writer_for_test<R: Send + 'static>(
        &self,
        work: impl FnOnce(
                &mut grapt_session::inbox::LentInbox<'_>,
                &SessionId,
                &FilesystemArtifactStore,
            ) -> R
            + Send
            + 'static,
    ) -> Result<R, String> {
        let (session, artifacts) = (self.session.clone(), self.artifacts.clone());
        on_test_writer(&self.gateway, move |inbox| {
            work(inbox, &session, &artifacts)
        })
    }

    /// Queue `texts` as agent messages to this continuation's Session from a
    /// background child it admitted, as `send_message` does.
    pub(crate) fn queue_agent_mail_for_test(&self, texts: &[String]) -> Result<(), String> {
        use grapt_session::subagent::{
            service, AgentMessageRequest, SubagentAdmission, SubagentMode,
        };
        use grapt_store::{AggregateId, AppendInput};
        let (parent, texts) = (self.session.clone(), texts.to_vec());
        on_test_writer(&self.gateway, move |inbox| -> Result<(), String> {
            let error = |error: &dyn std::fmt::Display| error.to_string();
            let child: SessionId = "ses_mail_sender".parse().map_err(|e| error(&e))?;
            service::ensure_schema_on(inbox.store()).map_err(|e| error(&e))?;
            service::open_on(
                inbox.store(),
                &SubagentAdmission {
                    operation: grapt_types::OperationId::new("op_mail_sender".to_owned())
                        .ok_or("operation")?,
                    subagent: grapt_types::SubagentOperationId::new("sub_mail_sender")
                        .ok_or("subagent")?,
                    child: child.clone(),
                    parent: parent.clone(),
                    agent: grapt_types::AgentId::new("agt_mail_sender").ok_or("agent")?,
                    model: None,
                    description: "mail sender".into(),
                    mode: SubagentMode::Background,
                    tool_call: None,
                    effective_graph: grapt_types::EffectiveGraphId::new("efg_mail_sender")
                        .ok_or("graph")?,
                },
                1,
            )
            .map_err(|e| error(&e))?;
            let store = inbox.store_mut();
            let aggregate = AggregateId::Session(child.clone());
            store.elect_writer(&aggregate).map_err(|e| error(&e))?;
            for (index, text) in texts.iter().enumerate() {
                let call = format!("call_mail_{index}");
                let writer = store.fencing_token(&aggregate).map_err(|e| error(&e))?;
                let data = serde_json::json!({"sessionID":child.as_str(),
                    "assistantMessageID":"msg_mail_sender", "callID":call, "name":"send_message"});
                let id: grapt_types::EventId = format!("evt_mail_call_{index}")
                    .parse()
                    .map_err(|e: grapt_types::IdError| error(&e))?;
                store
                    .append(
                        AppendInput {
                            id: &id,
                            aggregate: aggregate.clone(),
                            writer,
                            kind_name: "session.tool.input.started",
                            version: grapt_types::EventVersion::new(1).ok_or("version")?,
                            created_ms: 2,
                            data: &data,
                        },
                        &mut [],
                    )
                    .map_err(|e| error(&e))?
                    .1
                    .discard();
                service::send_message_unless_cancelled_on(
                    store,
                    &AgentMessageRequest {
                        sender: &child,
                        target: &parent,
                        call: &grapt_types::ToolCallId::new(call).ok_or("call")?,
                        text,
                        created_ms: 3,
                    },
                    || false,
                )
                .map_err(|e| error(&e))?;
            }
            Ok(())
        })?
    }
}
