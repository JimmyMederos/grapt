//! Fixtures for the continuation tests: a promoted input and an empty
//! durable continuation over scratch storage.
use super::*;

/// Run `work` on `gateway`'s writer thread and wait for it.
#[cfg(test)]
pub(in crate::dogfood) fn on_test_writer<R: Send + 'static>(
    gateway: &InboxGateway,
    work: impl FnOnce(&mut grapt_session::inbox::LentInbox<'_>) -> R + Send + 'static,
) -> Result<R, String> {
    crate::dogfood::read_projection::blocking(|| gateway.exclusive_blocking(work))
        .map_err(|error| error.to_string())
}

#[cfg(test)]
pub(in crate::dogfood) fn promote_test_input(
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
pub(in crate::dogfood) struct TestContinuationScratch {
    root: std::path::PathBuf,
    _gateway: crate::dogfood::test_gateway::TestGateway,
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
    pub(in crate::dogfood) fn after_no_progress_for_test(self) -> Result<Self, String> {
        let registry = compaction_recovery::Registry::default();
        let earlier = "msg_d2a_no_progress"
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        compaction_recovery::Session::new(registry.clone(), self.session.clone(), earlier)
            .failed(compaction_recovery::Cause::NoProgress);
        Ok(self.with_compaction_recovery(registry))
    }

    pub(in crate::dogfood) fn empty_for_test(
        label: &str,
    ) -> Result<(Self, TestContinuationScratch), String> {
        Self::with_prompt_for_test(label, "hello")
    }

    pub(in crate::dogfood) fn with_prompt_for_test(
        label: &str,
        prompt: &str,
    ) -> Result<(Self, TestContinuationScratch), String> {
        Self::with_prompts_for_test(label, &[], prompt)
    }

    /// A continuation whose `earlier` inputs were promoted, unanswered,
    /// before the current `prompt`.
    pub(in crate::dogfood) fn with_prompts_for_test(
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
        let fixture = crate::dogfood::test_gateway::TestGateway::start(store)?;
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
