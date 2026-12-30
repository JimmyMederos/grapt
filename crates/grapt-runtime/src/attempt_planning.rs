//! The attempt planner port and typed pre-provider refusal semantics.
use crate::step::HistoryGeneration;
use grapt_provider::{request::ProviderRequest, PhysicalAttemptAuthoritySnapshot};
use grapt_types::{PhysicalAttemptId, StepNumber};

/// How the last request a planner sent ended, as its transport saw it: a
/// terminal answer, or a refusal classified as a context overflow, of which
/// a body-size refusal (HTTP 413 or an explicit request-size code) is one.
/// Cleared when the planner sends its next request.
#[derive(Clone, Debug, Default)]
pub struct SendOutcome(std::sync::Arc<(std::sync::atomic::AtomicU8, std::sync::atomic::AtomicU64)>);

impl SendOutcome {
    const ANSWERED: u8 = 1;
    const OVERFLOW: u8 = 2;
    const BODY_SIZE: u8 = 3;

    fn load(&self) -> u8 {
        self.0 .0.load(std::sync::atomic::Ordering::Acquire)
    }

    fn store(&self, outcome: u8) {
        self.0
             .0
            .store(outcome, std::sync::atomic::Ordering::Release);
    }

    /// A new request is sent; nothing is known of it yet.
    pub fn clear(&self) {
        self.store(0);
        self.0 .1.store(0, std::sync::atomic::Ordering::Release);
    }

    /// Record the serialized HTTP body length the transport staged for this attempt.
    pub fn record_wire_bytes(&self, bytes: u64) {
        self.0 .1.store(bytes, std::sync::atomic::Ordering::Release);
    }

    /// The serialized HTTP body length staged for this attempt, if measured.
    pub fn wire_bytes(&self) -> Option<u64> {
        let bytes = self.0 .1.load(std::sync::atomic::Ordering::Acquire);
        (bytes != 0).then_some(bytes)
    }

    /// The provider answered the request to its terminal, with or without
    /// reporting usage.
    pub fn answered(&self) -> bool {
        self.load() == Self::ANSWERED
    }

    /// The request was refused as a context overflow, its body size included.
    pub fn overflow_refused(&self) -> bool {
        matches!(self.load(), Self::OVERFLOW | Self::BODY_SIZE)
    }

    /// The request was refused for its body size.
    pub fn body_size_refused(&self) -> bool {
        self.load() == Self::BODY_SIZE
    }

    /// Record what `fragment` shows of the request, `body_size` the
    /// transport's own body-size refusal. A body-size refusal is never
    /// lowered to a plain overflow.
    pub fn observe(&self, fragment: Option<&grapt_provider::AttemptFragment>, body_size: bool) {
        use grapt_provider::{AttemptFragment, FailureClassification};
        if body_size {
            self.store(Self::BODY_SIZE);
            return;
        }
        match fragment {
            Some(AttemptFragment::ProviderTerminal { .. }) => self.store(Self::ANSWERED),
            Some(AttemptFragment::ProviderFailure {
                classification: Some(FailureClassification::ContextOverflow),
                ..
            }) if !self.body_size_refused() => self.store(Self::OVERFLOW),
            _ => {}
        }
    }
}

/// One attempt's model-facing inputs: the authority snapshot carrying the
/// registry-issued target and the request built from the current history
/// generation. A fresh pair per attempt: the binding consumes the issuance.
#[allow(
    missing_debug_implementations,
    reason = "it carries a model-visible request; a derived formatter would print it"
)]
pub struct PlannedAttempt {
    pub context: Option<grapt_types::RequestContextIdentity>,
    pub operation_mail: Option<grapt_session::inbox::operation_mail::OperationMailBatch>,
    pub authority: PhysicalAttemptAuthoritySnapshot,
    /// The closed provider dispatch, not one route's request type.
    ///
    /// PROVIDER-1 widened this from `ChatGptCodexRequest`. A runtime pinned to
    /// one family could not plan an attempt for the three the provider crate
    /// now serves, and the opener already refuses a request whose family is not
    /// the one it was configured for — so the narrowing this field used to
    /// perform was never the thing keeping the pairing honest.
    pub request: ProviderRequest,
}

/// Closed operational cause, independent of the human-readable detail.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlanRefusalCause {
    #[default]
    Terminal,
    CapacityBusy,
    ContextUnfittable,
}

/// Why a plan could not be produced, retaining transient local contention.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{detail}")]
pub struct PlanRefusal {
    pub cause: PlanRefusalCause,
    pub detail: String,
    #[source]
    source: Option<crate::SharedError<dyn std::error::Error + Send + Sync>>,
    /// A recoverable history refusal that must enter the ordinary compactor.
    pub compaction: Option<grapt_types::CompactionTrigger>,
}

impl PlanRefusal {
    pub fn new(detail: String, compaction: Option<grapt_types::CompactionTrigger>) -> Self {
        Self {
            cause: PlanRefusalCause::Terminal,
            detail,
            source: None,
            compaction,
        }
    }

    pub fn from_source(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self {
            cause: PlanRefusalCause::Terminal,
            detail: source.to_string(),
            source: Some(crate::SharedError::erased(source)),
            compaction: None,
        }
    }

    pub fn capacity_busy() -> Self {
        Self {
            cause: PlanRefusalCause::CapacityBusy,
            detail: "waiting for capacity".into(),
            source: None,
            compaction: None,
        }
    }

    pub fn context_unfittable(detail: String) -> Self {
        Self {
            cause: PlanRefusalCause::ContextUnfittable,
            detail,
            source: None,
            compaction: None,
        }
    }
}

impl From<String> for PlanRefusal {
    fn from(detail: String) -> Self {
        Self::new(detail, None)
    }
}

/// A transient reader wait or a genuine failure of context admission.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ContextAdmissionRefusal {
    #[error("waiting for capacity")]
    CapacityBusy,
    #[error("context admission failed: {0:?}")]
    Context(grapt_types::ContextFailure),
    #[error("context admission failed: CompactionFailed")]
    ConfirmedUsageUnavailable(#[source] crate::SharedError<dyn std::error::Error + Send + Sync>),
}

impl ContextAdmissionRefusal {
    pub fn confirmed_usage_unavailable(
        error: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::ConfirmedUsageUnavailable(crate::SharedError::erased(error))
    }
}

impl From<grapt_types::ContextFailure> for ContextAdmissionRefusal {
    fn from(failure: grapt_types::ContextFailure) -> Self {
        Self::Context(failure)
    }
}

impl From<String> for ContextAdmissionRefusal {
    fn from(_: String) -> Self {
        Self::Context(grapt_types::ContextFailure::CompactionFailed)
    }
}

/// A context refusal and its optional payload-free continuity diagnosis.
/// Recovery guidance never changes the canonical context failure class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextPreparationFailure {
    Context(grapt_types::ContextFailure),
    Continuity(grapt_session::execution::ContinuityFailure),
}

impl From<grapt_types::ContextFailure> for ContextPreparationFailure {
    fn from(failure: grapt_types::ContextFailure) -> Self {
        Self::Context(failure)
    }
}

/// What becomes known of an admitted request once it is staged.
#[derive(Debug, Clone, Default)]
pub struct SentRequest {
    /// The staged body's own parts, when it was compared at all.
    pub fingerprint: Option<grapt_types::request_cache::RequestCacheFingerprint>,
    /// What the provider first reports of it.
    pub usage: grapt_provider::ReportedUsage,
}

impl SentRequest {
    pub(crate) fn of(staged: &grapt_provider::OpenedAttempt) -> Self {
        Self {
            fingerprint: staged.cache_fingerprint(),
            usage: staged.reported_usage(),
        }
    }
}

/// Supplies each attempt's authority and request. `generation` is the history
/// generation the attempt must be built from: a rebuilt attempt receives the
/// post-compaction value and must plan over the reloaded history, never the one
/// that overflowed.
pub trait AttemptPlan: Send {
    /// Bind the transport's effective request tier before planning on its route.
    fn set_service_tier(&mut self, _tier: Option<grapt_provider::ServiceTier>) {}

    /// Rebuild the next request for this already configured target. Return
    /// false if the planner cannot adopt it without losing context.
    fn fallback_to(&mut self, _target: &grapt_provider::fallback::FallbackTarget) -> bool {
        false
    }

    /// Read-only projection of the Step driver's backoff, never retry policy.
    fn retrying(&mut self, _notice: Option<crate::step::RetryNotice>) {}

    /// Rebind read-only context after a promoted human input joins recovery.
    fn promote_input(
        &mut self,
        _input: &grapt_types::MessageId,
    ) -> Result<(), crate::step::InputContextError> {
        Ok(())
    }

    /// Can the next Step reload a committed tool exchange after a stream cut?
    fn supports_stream_recovery(&self) -> bool {
        false
    }

    /// Retain partial output and cue the next ordinary Step, if supported.
    /// The runtime's chain policy supplies the bound; this never opens I/O.
    fn output_continuation(&mut self, _kind: crate::step::OutputContinuation) -> bool {
        false
    }

    /// The next attempt starts to wait for its place on the transport, before
    /// it is planned.
    fn preparing(&mut self) {}

    /// Bind a disposable accounting projection to the exact reserved attempt.
    fn admitted(&mut self, _attempt: &PhysicalAttemptId) {}

    /// The admitted request is sent next, and `sent` follows it.
    fn sending(&mut self, _sent: SentRequest) {}

    /// Where the transport records how each request this planner sent
    /// ended: answered, or refused as an overflow or for its body size.
    fn send_outcome_observer(&self) -> Option<SendOutcome> {
        None
    }

    /// Assess the complete request before minting or reserving its attempt.
    /// A threshold decision grants no provider or campaign authority.
    fn context_admission(
        &mut self,
        _planned: &PlannedAttempt,
    ) -> Result<Option<grapt_types::CompactionTrigger>, ContextAdmissionRefusal> {
        Ok(None)
    }

    /// Payload-free completed-work signals for the preparation inactivity bound.
    /// The value identifies the active stage after that work has completed.
    fn context_preparation_progress(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<crate::step::ContextPreparationStage>> {
        None
    }

    /// Refresh external context through the product-owned boundary before the
    /// synchronous request plan. No provider receipt or identity exists yet.
    fn refresh_context(
        &mut self,
        _step: StepNumber,
        _generation: HistoryGeneration,
    ) -> crate::BoxFuture<'_, Result<(), ContextPreparationFailure>> {
        Box::pin(async { Ok(()) })
    }

    /// Evaluate whether a normally completed chain should run one bounded
    /// continuation Step instead of closing. Defaulted to Ok(false).
    fn continue_on_idle(
        &mut self,
    ) -> crate::BoxFuture<'_, Result<bool, crate::step::ContextCleanupError>> {
        Box::pin(async { Ok(false) })
    }

    /// Close the chain's context resources before the owning drain drops it.
    fn shutdown(&mut self) -> crate::BoxFuture<'_, Result<(), crate::step::ContextCleanupError>> {
        Box::pin(async { Ok(()) })
    }

    /// Runs after preparation completes or is cancelled. The Step driver bounds
    /// cleanup and lets a live owner retain scan progress on ordinary completion.
    fn finish_context(
        &mut self,
        _cancelled: bool,
    ) -> crate::BoxFuture<'_, Result<(), crate::step::ContextCleanupError>> {
        Box::pin(async { Ok(()) })
    }

    fn plan(
        &mut self,
        step: StepNumber,
        ordinal: u32,
        generation: HistoryGeneration,
    ) -> Result<PlannedAttempt, PlanRefusal>;
}

pub(crate) mod capacity;
