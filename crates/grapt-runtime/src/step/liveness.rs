//! What shows that a provider is at work on an attempt, and how long it may
//! hold one open.
use super::*;

#[derive(Debug, Default)]
struct ProviderWaitsInner {
    active: std::sync::atomic::AtomicUsize,
    in_cooldown: AtomicBool,
}

/// A read-only view of one source's provider I/O and retry sleeps.
#[derive(Clone, Debug, Default)]
pub struct ProviderWaits(Arc<ProviderWaitsInner>);

impl ProviderWaits {
    pub fn waiting(&self) -> bool {
        self.0.active.load(Ordering::Acquire) > 0 && !self.0.in_cooldown.load(Ordering::Acquire)
    }

    pub(crate) fn begin(&self) -> ProviderWait<'_> {
        if self.0.active.fetch_add(1, Ordering::AcqRel) == 0 {
            self.0.in_cooldown.store(false, Ordering::Release);
        }
        ProviderWait(&self.0)
    }

    pub(crate) fn tracking_cooldown(
        &self,
        observer: grapt_provider::ProviderActivityObserver,
    ) -> grapt_provider::ProviderActivityObserver {
        let waits = self.clone();
        Arc::new(move |activity| {
            waits.observe(activity);
            observer(activity);
        })
    }

    /// A shared cooldown can be extended by other sessions. The driver's
    /// deadlines are suspended then, so the caller must keep its own bound.
    pub(crate) fn observe(&self, activity: grapt_provider::ProviderActivity) {
        use grapt_provider::ProviderActivity;
        match activity {
            ProviderActivity::WaitingForCooldown => {
                self.0.in_cooldown.store(true, Ordering::Release)
            }
            ProviderActivity::CooldownFinished => {
                self.0.in_cooldown.store(false, Ordering::Release)
            }
            ProviderActivity::Heartbeat | ProviderActivity::Working => {}
        }
    }
}

/// Owned by the pending future, including when the reader task is aborted.
pub(crate) struct ProviderWait<'a>(&'a ProviderWaitsInner);

impl Drop for ProviderWait<'_> {
    fn drop(&mut self) {
        if self.0.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.in_cooldown.store(false, Ordering::Release);
        }
    }
}

/// Cooldown consumes no provider idle budget. Every activity but the wait for
/// one establishes a new deadline without generating durable output. The end of
/// a cooldown, and a model at work without a fragment to show it, also restart
/// the wait for output. Only what the provider sent signals `heartbeats`:
/// waiting for a cooldown to end is not evidence that its stream is alive.
pub(crate) fn provider_activity<O>(
    owner: &ProgressOwner<O>,
) -> (
    grapt_provider::ProviderActivityObserver,
    watch::Receiver<Option<tokio::time::Instant>>,
) {
    use grapt_provider::ProviderActivity;
    let (sender, receiver) = watch::channel(Some(tokio::time::Instant::now()));
    let (heartbeats, output) = (Arc::clone(&owner.heartbeats), Arc::clone(&owner.output));
    let observer = Arc::new(move |activity| {
        sender.send_replace(match activity {
            ProviderActivity::WaitingForCooldown => None,
            ProviderActivity::CooldownFinished => {
                output.notify_one();
                Some(tokio::time::Instant::now())
            }
            ProviderActivity::Heartbeat => {
                heartbeats.notify_one();
                Some(tokio::time::Instant::now())
            }
            ProviderActivity::Working => {
                heartbeats.notify_one();
                output.notify_one();
                Some(tokio::time::Instant::now())
            }
        });
    });
    (observer, receiver)
}

/// Resolves with the bound a provider reached by holding an attempt open:
/// `no_output` passed without an `output` signal, or the attempt `ends`.
/// Output restarts the first; nothing moves the second.
pub(crate) async fn until_held_too_long(
    output: &Notify,
    no_output: Duration,
    ends: tokio::time::Instant,
) -> AttemptCancelCause {
    use tokio::time::{timeout_at, Instant};
    loop {
        let until = ends.min(Instant::now() + no_output);
        let silent = timeout_at(until, output.notified()).await.is_err();
        if Instant::now() >= ends {
            return AttemptCancelCause::AttemptDeadline;
        }
        if silent {
            return AttemptCancelCause::ProviderDeadline;
        }
    }
}

/// Whether the model produced something. An opened or empty block, an empty
/// text or tool-input delta or a usage report does not show that a stream is
/// getting anywhere. An empty reasoning delta does: a provider that hides the
/// model's reasoning sends one for each piece it withholds. Such a block has no
/// bound but the attempt's own, which nothing restarts.
fn is_model_output(fragment: &AttemptFragment) -> bool {
    match fragment {
        AttemptFragment::TextDelta { text, .. } | AttemptFragment::ToolInputDelta { text, .. } => {
            !text.is_empty()
        }
        AttemptFragment::ReasoningDelta { .. } => true,
        // A signed or redacted block's content is the state it closes with.
        AttemptFragment::TextClosed { state, .. }
        | AttemptFragment::ReasoningClosed { state, .. } => state.is_present(),
        AttemptFragment::ToolInputOpened { .. }
        | AttemptFragment::ToolInputClosed { .. }
        | AttemptFragment::ToolInputInvalid { .. }
        | AttemptFragment::ToolCalled { .. }
        | AttemptFragment::HostedToolResult { .. }
        | AttemptFragment::HostedToolFailed { .. }
        | AttemptFragment::ProviderTerminal { .. }
        | AttemptFragment::ProviderFailure { .. } => true,
        AttemptFragment::AttemptOpened
        | AttemptFragment::TextOpened { .. }
        | AttemptFragment::ReasoningOpened { .. }
        | AttemptFragment::Usage { .. } => false,
    }
}

/// Wraps the caller's owner and signals AFTER each successful commit, so the
/// stall watchdog measures silence since the last durable fact rather than
/// since the loop happened to sample.
pub(crate) struct ProgressOwner<O> {
    pub(crate) inner: O,
    pub(crate) progress: Arc<Notify>,
    pub(crate) provider_finished: Arc<AtomicBool>,
    /// The model has sent content, not merely opened its stream.
    pub(crate) content_started: Arc<AtomicBool>,
    /// Signalled after each commit of real model output, by reasoning that
    /// commits nothing, and when a cooldown that kept the request from being
    /// sent ends.
    pub(crate) output: Arc<Notify>,
    /// Signalled by each keep-alive and well-formed provider event; repeats
    /// before the attempt looks coalesce into one.
    pub(crate) heartbeats: Arc<Notify>,
}

impl<O> ProgressOwner<O> {
    pub(crate) fn new(inner: O) -> Self {
        Self {
            inner,
            progress: Arc::new(Notify::new()),
            provider_finished: Arc::new(AtomicBool::new(false)),
            content_started: Arc::new(AtomicBool::new(false)),
            output: Arc::new(Notify::new()),
            heartbeats: Arc::new(Notify::new()),
        }
    }
}

impl<O: AttemptOwner> AttemptOwner for ProgressOwner<O> {
    fn select_attempt_model(&mut self, model: grapt_types::ModelRef) {
        self.inner.select_attempt_model(model);
    }

    fn can_switch_provider(&self) -> bool {
        self.inner.can_switch_provider()
    }

    fn heartbeats(&self) -> Option<Arc<Notify>> {
        Some(Arc::clone(&self.heartbeats))
    }

    fn committed_output(&self) -> bool {
        self.inner.committed_output()
    }

    fn replayed_local_call(
        &mut self,
        call: &grapt_types::ToolCallId,
        tool: &str,
        input: &str,
    ) -> bool {
        self.inner.replayed_local_call(call, tool, input)
    }

    async fn call_recorded(&mut self, call: &grapt_types::ToolCallId) -> Result<bool, OwnerError> {
        self.inner.call_recorded(call).await
    }

    fn capture_hosted_output(
        &mut self,
        text: &str,
    ) -> Result<grapt_types::ToolTerminalArtifact, OwnerError> {
        self.inner.capture_hosted_output(text)
    }

    fn capture_diagnostic_detail(
        &mut self,
        text: &str,
    ) -> Result<grapt_types::ToolTerminalArtifact, OwnerError> {
        self.inner.capture_diagnostic_detail(text)
    }

    async fn commit(&mut self, fact: DurableFact) -> Result<(), OwnerError> {
        self.commit_borrowed(&fact).await
    }

    async fn commit_borrowed(&mut self, fact: &DurableFact) -> Result<(), OwnerError> {
        let provider_finished = matches!(
            fact,
            DurableFact::Fragment { fragment }
                if matches!(fragment.as_ref(),
                    grapt_provider::AttemptFragment::ProviderTerminal { .. }
                    | grapt_provider::AttemptFragment::ProviderFailure { .. })
        );
        let content = matches!(
            fact,
            DurableFact::Fragment { fragment }
                if !matches!(fragment.as_ref(),
                    grapt_provider::AttemptFragment::AttemptOpened
                    | grapt_provider::AttemptFragment::Usage { .. })
        );
        let output =
            matches!(fact, DurableFact::Fragment { fragment } if is_model_output(fragment));
        // Signal only on success: a refused commit is not progress.
        self.inner.commit_borrowed(fact).await?;
        if content {
            self.content_started.store(true, Ordering::Relaxed);
        }
        if provider_finished {
            self.provider_finished.store(true, Ordering::Relaxed);
        }
        self.progress.notify_one();
        if output {
            self.output.notify_one();
        }
        Ok(())
    }

    fn notify(&mut self, fact: &DurableFact) {
        self.inner.notify(fact)
    }

    fn observe(&mut self, observation: Observation) {
        self.inner.observe(observation)
    }
}

#[cfg(test)]
mod tests {
    use super::ProviderWaits;
    use grapt_provider::ProviderActivity;

    #[test]
    fn only_the_last_guard_ends_a_provider_wait() {
        let waits = ProviderWaits::default();
        let first = waits.begin();
        let second = waits.begin();
        drop(first);
        assert!(waits.waiting());
        drop(second);
        assert!(!waits.waiting());
    }

    #[test]
    fn cooldown_notifications_cannot_create_a_wait() {
        let waits = ProviderWaits::default();
        let guard = waits.begin();
        waits.observe(ProviderActivity::WaitingForCooldown);
        drop(guard);
        waits.observe(ProviderActivity::CooldownFinished);
        assert!(!waits.waiting());
        waits.observe(ProviderActivity::WaitingForCooldown);
        let _next = waits.begin();
        assert!(waits.waiting());
    }
}
