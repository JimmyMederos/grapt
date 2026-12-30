use super::compaction_recovery::Cause;
use super::summarization::{SummaryPreparation, SUMMARY_INSTRUCTION};
use super::*;
use crate::cache_scope::CacheAffinity;
use grapt_engine::continuation::evidence_rehydration::{self, VerifiedEvidenceSnapshot};
use grapt_provider::{PhysicalAttemptAuthoritySnapshot, ProtocolFamily, ProviderRequest};
use grapt_runtime::{
    CompactionContext, CompactionError, CompactionFailure, PlannedAttempt, ProviderCompactionCall,
    StepOutcome,
};
use grapt_store::artifact::{ArtifactKind, CaptureBound, Sensitivity};
use grapt_types::{
    ClockAuthority, CompactionDescriptor, CompactionDescriptorParts, CompactionId,
    CompactionSummary, CompactionTrigger, ContextWindowId, EventId, IdAuthority,
    InterruptionSource, NextRequestRef, RetainedHistory, RetentionPolicyVersion,
};

mod descriptor_commit;
mod deterministic_fallback;
mod plans;
mod provider_call;
mod public_event;
mod summary_call;
pub(crate) use summary_call::REFUSED_SUMMARY;

/// The provider-compaction fallback when hosted search was on offer and the
/// response was anything but exactly one compaction item.
pub(super) const NOT_SINGLE_ITEM: &str = "compaction-response-not-single-item";
/// The most a provider compaction's items may serialize to together: one
/// item may use all of it.
const MAX_COMPACTION_TOTAL_BYTES: usize = grapt_provider::MAX_COMPACTION_ITEM_BYTES;

/// Inputs for committing one validated compaction descriptor.
struct CommitInput<'a> {
    id: CompactionId,
    step: grapt_types::StepNumber,
    prepared: SummaryPreparation,
    summary: CommittedSummary<'a>,
    verified_evidence: Option<VerifiedEvidenceSnapshot>,
    trigger: CompactionTrigger,
    rebuilt_estimate: Option<u64>,
    server: Option<retained::ServerOutcome>,
}

/// What a committed descriptor stands on.
enum CommittedSummary<'a> {
    /// Grapt's own summary text.
    Text(&'a str),
    /// The provider's opaque compaction items.
    Provider(ProviderCompaction),
}

/// A provider compaction a compaction_trigger call returned, validated.
struct ProviderCompaction {
    /// The committed item count.
    items: usize,
    /// The exact artifact the commit captures: the provider's states as
    /// received, bounded HERE so an oversized one selects the fallback.
    envelope: String,
    bytes: usize,
    compatibility: grapt_types::SummaryCompatibility,
    tokens: (Option<u64>, Option<u64>),
    /// Text beside the items, ignored by the commit.
    ignored_text_bytes: usize,
    /// The items as the next coding request replays them.
    replays: Vec<grapt_provider::ProviderReplay>,
}

/// What a compaction mints, timestamps and announces with.
pub(crate) struct CompactionAuthorities {
    pub(crate) feedback: crate::session_status::RetryFeedback,
    pub(crate) ids: Arc<dyn IdAuthority + Send + Sync>,
    pub(crate) clock: Arc<dyn ClockAuthority + Send + Sync>,
    pub(crate) hub: Arc<grapt_api::wire::DogfoodEventHub>,
}

pub(crate) struct ProductCompactor {
    feedback: crate::session_status::RetryFeedback,
    hooks: Option<Arc<crate::hooks::HookRuntime>>,
    continuation: DurableContinuation,
    prompt: String,
    call: ProviderCompactionCall,
    targets: Arc<dyn crate::target_authority::ProductTargetAuthority>,
    ids: Arc<dyn IdAuthority + Send + Sync>,
    clock: Arc<dyn ClockAuthority + Send + Sync>,
    admission_diagnosis: super::admission::DiagnosisSlot,
    hub: Arc<grapt_api::wire::DogfoodEventHub>,
    /// `compaction.server_side`: an OpenAI Responses route compacts on the
    /// provider first.
    server_side: bool,
    /// The proactive ceiling admission compacts at: `None` when `auto` is
    /// off, else the configured token limit, if any, beside the 90% one.
    ceiling: Option<Option<u64>>,
    failure_cause: Option<Cause>,
    /// Encoded body bytes of the last native or text request refused for size:
    /// Grapt's own summary request in the same run stays strictly below it.
    size_ceiling: Option<u64>,
    /// The run ended without a descriptor because the summary would not
    /// shrink the request a refused body bounds ([`Self::keep_prior`]): it
    /// returns success, but published nothing, which settlement honours.
    kept_prior: bool,
    /// This run answers a coding request refused for its body size, which
    /// the trimmed request that follows answers whether or not it summarizes.
    body_overflow: bool,
    /// Encoded body bytes of the request this run replaces, as sent: the
    /// admitted coding request, or the trimmed one kept only for sizing,
    /// measured before a provider compaction's cut narrows its snapshot.
    replaced_wire: Option<u64>,
    manual_instructions: Option<String>,
    cache_affinity: Option<CacheAffinity>,
    evidence_host: Option<super::evidence_host::ProductEvidenceHost>,
    compiler_mode: grapt_types::request_cache::ContextCompilerMode,
}

impl std::fmt::Debug for ProductCompactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProductCompactor")
            .field("session", &self.continuation.session)
            .finish_non_exhaustive()
    }
}

impl ProductCompactor {
    pub(crate) fn new(
        continuation: DurableContinuation,
        prompt: String,
        call: ProviderCompactionCall,
        targets: Arc<dyn crate::target_authority::ProductTargetAuthority>,
        authorities: CompactionAuthorities,
        admission_diagnosis: super::admission::DiagnosisSlot,
    ) -> Self {
        Self {
            hooks: None,
            continuation,
            prompt,
            call,
            targets,
            feedback: authorities.feedback,
            ids: authorities.ids,
            clock: authorities.clock,
            admission_diagnosis,
            hub: authorities.hub,
            server_side: false,
            ceiling: Some(None),
            failure_cause: None,
            size_ceiling: None,
            kept_prior: false,
            body_overflow: false,
            replaced_wire: None,
            manual_instructions: None,
            cache_affinity: None,
            evidence_host: None,
            compiler_mode: grapt_types::request_cache::ContextCompilerMode::default(),
        }
    }

    pub(crate) fn with_evidence_context(
        mut self,
        workspace_root: std::path::PathBuf,
        service_root: std::path::PathBuf,
        policy: crate::permission_preset::ResolvedPolicy,
        file_rehydration_blocked_by_hooks: bool,
    ) -> Self {
        self.evidence_host = Some(super::evidence_host::ProductEvidenceHost::new(
            workspace_root,
            service_root,
            policy,
            file_rehydration_blocked_by_hooks,
            Arc::clone(&self.continuation.gateway),
            Arc::clone(&self.continuation.artifacts),
            self.continuation.session.clone(),
        ));
        self
    }

    pub(super) async fn verify_evidence(
        &self,
        nominations: evidence_rehydration::ReferenceNominations,
        existing: Vec<CodexInputItem>,
    ) -> Option<VerifiedEvidenceSnapshot> {
        let host = self.evidence_host.clone()?;
        Box::pin(host.verify_snapshot(nominations, existing)).await
    }

    pub(crate) fn with_compiler_mode(
        mut self,
        mode: grapt_types::request_cache::ContextCompilerMode,
    ) -> Self {
        self.compiler_mode = mode;
        self
    }
    pub(crate) fn with_cache_affinity(mut self, affinity: CacheAffinity) -> Self {
        self.cache_affinity = Some(affinity);
        self
    }

    pub(crate) fn promote_input(
        &mut self,
        input: &MessageId,
    ) -> Result<(), grapt_runtime::InputContextError> {
        self.prompt = self.continuation.promote_input(input)?;
        let hub = self.hub.clone();
        let session = self.continuation.session.clone();
        let input = input.clone();
        if let Err(error) = crate::application::read_projection::blocking(|| {
            self.continuation.gateway.exclusive_blocking(move |inbox| {
                crate::application::input_events::publish_promoted(inbox, &hub, &session, &input);
            })
        }) {
            self.hub.invalidate_session_because(
                &self.continuation.session,
                &format!("promoted input publication is unavailable: {error}"),
            );
        }
        Ok(())
    }

    pub(crate) fn with_server_side(mut self, server_side: bool) -> Self {
        self.server_side = server_side;
        self
    }

    /// Judge a committed summary against the ceiling admission uses.
    pub(crate) fn with_ceiling(mut self, auto: bool, limit: Option<u64>) -> Self {
        self.ceiling = auto.then_some(limit);
        self
    }

    pub(crate) fn with_hooks(mut self, hooks: Arc<crate::hooks::HookRuntime>) -> Self {
        self.hooks = Some(hooks);
        self
    }

    /// PreCompact, then the compaction itself.
    async fn run_with_pre_hook(
        &mut self,
        context: CompactionContext,
    ) -> Result<(), CompactionFailure> {
        use crate::hooks::Event;
        let _compacting = self.feedback.compacting();
        if let Some(hooks) = &self.hooks {
            hooks
                .fire(Event::PreCompact, &self.continuation.session, None)
                .await
                .map_err(failed)?;
        }
        self.run(context).await
    }

    async fn post_compact(&self) {
        use crate::hooks::Event;
        if let Some(hooks) = &self.hooks {
            if let Err(reason) = hooks
                .fire(Event::PostCompact, &self.continuation.session, None)
                .await
            {
                // The descriptor already committed. Its hook failure is durable;
                // returning a compaction failure would invite a second compaction.
                crate::diagnostics::report(format!(
                    "PostCompact hook failed after commit: {reason}"
                ));
            }
        }
    }

    pub(crate) async fn compact(
        &mut self,
        context: CompactionContext,
    ) -> Result<Result<grapt_runtime::CompactionOutcome, CompactionFailure>, InterruptionSource>
    {
        use grapt_runtime::CompactionOutcome;
        let signal = context.cancellation.signal();
        let trigger = context.trigger;
        let interrupted = *signal.borrow();
        let settled = match interrupted {
            Some(by) => Err(by),
            None => {
                self.failure_cause = None;
                self.kept_prior = false;
                self.size_ceiling = if context.trigger
                    == grapt_types::CompactionTrigger::ContextOverflow
                    && self.admission_diagnosis.was_sent()
                {
                    self.overflow_body()
                } else {
                    None
                };
                if let Some(bytes) = self.size_ceiling {
                    self.continuation.body_refused(bytes);
                }
                self.body_overflow = self.size_ceiling.is_some();
                self.replaced_wire = (self.admission_diagnosis.sent_request())
                    .and_then(|request| self.wire_bytes(&request).ok());
                let result = self.run_with_pre_hook(context).await;
                // Sampled and recorded before PostCompact is awaited: an
                // interrupt during that hook cannot unrecord a committed
                // outcome or turn it into an interruption. A run that kept
                // the prior context committed nothing, though it succeeded.
                let interrupted = *signal.borrow();
                let published = committed(&result) && !self.kept_prior;
                if let Some(recovery) = &self.continuation.recovery {
                    let outcome = (&result, published);
                    record_outcome(recovery, outcome, interrupted, trigger, self.failure_cause);
                }
                if published {
                    self.post_compact().await;
                }
                settle(result, published, interrupted)
            }
        };
        let result = if trigger == CompactionTrigger::UserRequested {
            self.settle_requested(settled).await?
        } else {
            settled?
        };
        Ok(result.map(|()| {
            if self.kept_prior && trigger == CompactionTrigger::PolicyThreshold {
                CompactionOutcome::Deferred
            } else {
                CompactionOutcome::Reload
            }
        }))
    }

    /// A `/compact` that ends without a descriptor settles as the oracle's
    /// manual failure, so it never runs again. A failure is not the user's
    /// message failing: once settled, the Step continues on the uncompacted
    /// context (the failure is durable, which advances the generation the
    /// Step reloads). An interrupt still ends the Step.
    async fn settle_requested(
        &self,
        settled: Result<Result<(), CompactionFailure>, InterruptionSource>,
    ) -> Result<Result<(), CompactionFailure>, InterruptionSource> {
        let failed_compaction = match settled {
            Ok(Ok(())) => return Ok(Ok(())),
            Ok(Err(error)) => Ok(error),
            Err(by) => Err(by),
        };
        let reason = failed_compaction
            .as_ref()
            .map(|failure| failure.detail().into_owned())
            .unwrap_or_default();
        let session = self.continuation.session.clone();
        let clock = self.clock.clone();
        let aborted = failed_compaction.is_err();
        let event: Result<EventId, _> = format!("evt_{}", self.ids.mint().as_str()).parse();
        let written = match event {
            Ok(event) => self
                .continuation
                .gateway
                .exclusive(move |inbox| {
                    let failure = if aborted {
                        grapt_session::inbox::CompactionFailure::Aborted
                    } else {
                        grapt_session::inbox::CompactionFailure::Failed(&reason)
                    };
                    inbox
                        .fail_compaction(grapt_session::inbox::CompactionFailRequest {
                            event_id: &event,
                            session: &session,
                            failure,
                            created_ms: clock.now().as_millis(),
                        })
                        .map_err(CompactionSettlementError::WriteFailed)
                })
                .await
                .map_err(CompactionSettlementError::GatewayFailed)
                .and_then(std::convert::identity),
            Err(error) => Err(CompactionSettlementError::InvalidEvent(error)),
        };
        finish_requested(failed_compaction, written)
    }

    /// Say what this compaction was decided on: the estimate, how it was
    /// made, the input the provider last confirmed and the budget.
    fn report_admission(&self, id: &CompactionId, trigger: CompactionTrigger) {
        let Some(diagnosis) = self.admission_diagnosis.matching(trigger) else {
            return;
        };
        let session = &self.continuation.session;
        tracing::info!(
            session = session.as_str(),
            compaction = id.as_str(),
            ?trigger,
            estimate = diagnosis.estimate,
            estimate_basis = diagnosis.estimate_basis.method(),
            confirmed_input = diagnosis.confirmed,
            budget = diagnosis.budget,
            reasoning_replay_saturated = diagnosis.reasoning_omitted.is_some(),
            "compaction admission"
        );
        crate::diagnostics::report(format!(
            "session {session}: compaction {}: trigger={trigger:?} {diagnosis}",
            id.as_str()
        ));
    }

    async fn run(&mut self, context: CompactionContext) -> Result<(), CompactionFailure> {
        if let Some(target) = self.call.alternate_target() {
            self.targets = self
                .targets
                .fallback_target(&target)
                .map_err(CompactionFailure::failed_source)?;
            self.server_side = grapt_extensions::compaction_config::CompactionSettings::default()
                .server_side_on(self.targets.protocol_family());
        }
        self.manual_instructions = if context.trigger == CompactionTrigger::UserRequested {
            let session = self.continuation.session.clone();
            self.continuation
                .gateway
                .exclusive(move |inbox| inbox.pending_compaction(&session))
                .await
                .map_err(CompactionFailure::failed_source)?
                .map_err(CompactionFailure::failed_source)?
                .and_then(|pending| pending.instructions)
        } else {
            None
        };
        let id = CompactionId::new(self.ids.mint().as_str())
            .ok_or_else(|| failed("compaction identity is invalid"))?;
        self.report_admission(&id, context.trigger);
        let budget = self
            .targets
            .context_tokens()
            .ok_or_else(|| failed("selected model has no known context budget"))?;
        self.continuation.select_context_tokens(Some(budget));
        // Admission sends a repeating request uncompacted while it fits, so
        // reaching here means it no longer does: summarizing again would only
        // loop (CONTEXT-QUALITY-01 J04).
        if context.trigger != CompactionTrigger::UserRequested {
            if let Some(reason) = self
                .continuation
                .repeated_since_compaction()
                .map_err(CompactionFailure::failed_source)?
            {
                // A body refused for its size is answered by the trimmed
                // request that follows, not by summarizing again.
                if self.body_overflow {
                    return self.keep_prior(context.trigger, "nothing new since it was summarized");
                }
                return Err(CompactionFailure::Repeated { reason });
            }
        }
        let cancel = context.cancellation.signal();
        let recovery = deterministic_fallback::Recovery::for_request(
            self.compiler_mode,
            context.trigger,
            self.admission_diagnosis.policy_request_fits(),
        );
        use provider_call::ServerAttempt;
        let (server, held) = match self.try_server_compaction(&context, &id, budget).await? {
            ServerAttempt::Committed => return Ok(()),
            ServerAttempt::Skipped => (None, false),
            ServerAttempt::Fallback(outcome) => (Some(outcome), false),
            ServerAttempt::Held => (
                Some(retained::ServerOutcome::Fallback {
                    reason: summary_call::HELD_TOO_LONG.into(),
                }),
                true,
            ),
        };
        // History since the retained cut that is past the read bounds is
        // summarized from its newest bounded window; the oldest is dropped.
        let floor = self
            .continuation
            .summary_window_floor()
            .map_err(CompactionFailure::failed_source)?;
        self.continuation.set_summary_floor(floor);
        if let Some(floor) = floor {
            crate::diagnostics::report(format!(
                "session {}: compaction {id}: history is past the read bounds; summarizing the newest window from {}",
                self.continuation.session,
                floor.value()
            ));
        }
        // The quoted history fills what admission's calibrated charge admits.
        let step = context.step;
        let trigger = context.trigger;
        let summarized = if held {
            Err(summary_call::SummaryFailure::unusable(failed(
                summary_call::HELD_TOO_LONG,
            )))
        } else {
            self.summarize(&context, &id, budget).await
        };
        if cancel.borrow().is_some() {
            return Err(failed("summary cancelled before publication"));
        }
        self.finish_text_summary(deterministic_fallback::TextSummaryCompletion {
            recovery,
            id,
            step,
            trigger,
            budget,
            server,
            summarized,
            cancel: &cancel,
        })
        .await
    }

    /// Grapt's own summary. A summary call the provider refuses as a context
    /// overflow is made again with less of the oldest history, as the
    /// prior-art compactors drop the oldest item and retry; a warm summary
    /// that returned valid text but did not shrink the context is made again
    /// cold and tool-free when admission needs compaction. The runtime bounds
    /// the calls across all compactions in the Step.
    async fn summarize(
        &mut self,
        context: &CompactionContext,
        id: &CompactionId,
        budget: u64,
    ) -> Result<
        (
            SummaryPreparation,
            super::summary_owner::SummaryOwner,
            retained::SummaryPlan,
        ),
        summary_call::SummaryFailure,
    > {
        // A deferred policy attempt can spend the Step's entire allowance.
        // A subsequent overflow must then recover without another call.
        let used = self.call.calls_used();
        if used >= plans::MAX_OVERFLOW_TRIES {
            if self.admission_diagnosis.policy_deferred(context.step) {
                return Err(summary_call::SummaryFailure::overflow(
                    "summary call budget exhausted after deferral".into(),
                ));
            }
            return Err(failed("summary call budget exhausted").into());
        }
        let mut calls = used + 1;
        let mut delays = [100, 300].into_iter();
        let automatic = context.trigger != CompactionTrigger::UserRequested
            && self.compiler_mode == grapt_types::request_cache::ContextCompilerMode::Compiler;
        let history = self.summary_history(budget);
        let mut retry = None;
        loop {
            self.failure_cause = None;
            let plans::PlannedSummary {
                prepared,
                planned,
                plan,
                sent_bytes,
            } = self.planned_summary(id, budget, history, retry.take())?;
            let can_retry = calls < plans::MAX_OVERFLOW_TRIES;
            match summary_call::classify_attempt(
                self.run_summary(context, id, planned).await,
                |owner| {
                    evidence_rehydration::parse_nominations(owner.text())
                        .cleaned_summary
                        .len()
                },
                summary_call::AttemptContext {
                    removed_bytes: prepared.base_removed_bytes,
                    can_retry,
                    plan,
                    trigger: context.trigger,
                    is_anthropic: self.targets.protocol_family().is_anthropic(),
                },
            ) {
                summary_call::AttemptDecision::Accept(owner) => return Ok((prepared, owner, plan)),
                summary_call::AttemptDecision::RetryCold(reason) => {
                    crate::diagnostics::report(format!(
                        "session {}: compaction {id}: the warm summary {reason}; retrying cold",
                        self.continuation.session
                    ));
                }
                summary_call::AttemptDecision::ShrinkContext => {
                    self.size_ceiling = Some(sent_bytes);
                    crate::diagnostics::report(format!(
                        "session {}: compaction {id}: the provider refused the summary as a context overflow; dropping the oldest history, call {} of {}",
                        self.continuation.session,
                        calls + 1,
                        plans::MAX_OVERFLOW_TRIES
                    ));
                }
                summary_call::AttemptDecision::Fail(failure) => {
                    let summary_call::Origin::Transient(minimum) = failure.origin else {
                        return Err(failure);
                    };
                    let Some(delay) = delays
                        .next()
                        .filter(|_| automatic && can_retry)
                        .and_then(|millis| summary_call::retry_delay(millis, minimum))
                    else {
                        return Err(failure);
                    };
                    summary_call::backoff(context.cancellation.signal(), delay).await?;
                    // Each call needs a fresh authority. Preserve the plan shape
                    // rather than treating transport pressure as a size refusal.
                    calls += 1;
                    retry = (plan != retained::SummaryPlan::Warm).then_some(prepared);
                    continue;
                }
            }
            calls += 1;
            retry = Some(prepared);
        }
    }

    /// The token estimate of the coding request the summary leaves, beside
    /// its reserve; `None` only for a `StructuralBound` compaction when no
    /// coding request or envelope snapshot exists to judge against.
    fn rebuilt_estimate(
        &self,
        prepared: &SummaryPreparation,
        summary: &str,
        evidence: Option<&VerifiedEvidenceSnapshot>,
        trigger: CompactionTrigger,
        budget: u64,
    ) -> Result<Option<(u64, u32)>, CompactionFailure> {
        let rebuilt = prepared.rebuilt_input_with_evidence(summary, evidence);
        let estimate = self
            .admission_diagnosis
            .rebuilt_estimate_at(&rebuilt, Some(prepared.selection.from), budget)
            .map_err(|failure| {
                CompactionFailure::failed_source(AccountingError::Rebuilt(failure))
            })?;
        match estimate {
            Some(estimate) => Ok(Some(estimate)),
            None if trigger == CompactionTrigger::StructuralBound => Ok(None),
            // A `/compact` whose coding request could not be prepared has no
            // instructions, tools, window or body bound to judge its
            // replacement by, so it is never published unchecked.
            None if trigger == CompactionTrigger::UserRequested => {
                Err(CompactionFailure::NoProgress {
                    reason: UNVERIFIED_MANUAL.to_owned(),
                })
            }
            None => Err(failed("rebuilt coding request has no admission snapshot")),
        }
    }
}

pub(crate) use super::retained::provider_notice;

/// Why a `/compact` with no prepared coding request keeps its history.
const UNVERIFIED_MANUAL: &str = "the coding request could not be prepared to check the compacted context against, so the history it would replace was kept";

/// Whether `result` published a descriptor. Pre-commit fit validation ensures
/// an unfittable or over-ceiling replacement never commits a broken epoch.
fn committed(result: &Result<(), CompactionFailure>) -> bool {
    result.is_ok()
}

/// Record what a compaction left for the Session's next input: `result`,
/// and whether it `published` a descriptor. A committed outcome is recorded
/// whatever interrupted it; an unpublished one that was interrupted says
/// nothing against the compaction. One that kept the prior context succeeded
/// without publishing: the recovery the trimmed retry answers still stands.
fn record_outcome(
    recovery: &super::compaction_recovery::Session,
    (result, published): (&Result<(), CompactionFailure>, bool),
    interrupted: Option<InterruptionSource>,
    trigger: CompactionTrigger,
    transport: Option<Cause>,
) {
    if interrupted.is_some() && !published {
        return;
    }
    match result {
        Ok(()) if !published => {}
        Ok(()) => recovery.succeeded(),
        Err(_) => {
            recovery.failed(Cause::of_compaction(result, transport));
            if trigger != CompactionTrigger::UserRequested {
                recovery.report_failure();
            }
        }
    }
}

/// A published descriptor is durable history, so an interrupt that arrives
/// during or after its commit cannot report the compaction as interrupted; the
/// next Step boundary observes the interrupt instead. Only an unpublished
/// compaction, one that kept the prior context included, becomes the
/// interruption.
fn settle(
    result: Result<(), CompactionFailure>,
    published: bool,
    interrupted: Option<InterruptionSource>,
) -> Result<Result<(), CompactionFailure>, InterruptionSource> {
    match interrupted {
        Some(by) if !published => Err(by),
        _ => Ok(result),
    }
}

fn failed(reason: impl Into<String>) -> CompactionFailure {
    CompactionFailure::Failed(CompactionError {
        reason: reason.into(),
    })
}

#[derive(Debug, thiserror::Error)]
enum AccountingError {
    #[error("summary accounting failed: {0:?}")]
    Summary(grapt_types::ContextFailure),
    #[error("rebuilt coding request accounting failed: {0:?}")]
    Rebuilt(grapt_types::ContextFailure),
}

fn finish_requested(
    failure: Result<CompactionFailure, InterruptionSource>,
    written: Result<Option<grapt_session::inbox::PendingCompaction>, CompactionSettlementError>,
) -> Result<Result<(), CompactionFailure>, InterruptionSource> {
    match (failure, written) {
        (Err(by), _) => Err(by),
        (Ok(_), Ok(Some(_))) => Ok(Ok(())),
        (Ok(failure), Ok(None)) => Ok(Err(failure)),
        (Ok(failure), Err(error)) => Ok(Err(CompactionFailure::settlement_failed(
            failure,
            RequestedCompactionSettlementError(error),
        ))),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("requested compaction failed and could not settle: {0}")]
struct RequestedCompactionSettlementError(#[source] CompactionSettlementError);

#[derive(Debug, thiserror::Error)]
enum CompactionSettlementError {
    #[error("{0}")]
    WriteFailed(#[source] grapt_session::inbox::InboxError),
    #[error("{0}")]
    GatewayFailed(#[source] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    InvalidEvent(#[source] grapt_types::IdError),
}

#[derive(Debug, thiserror::Error)]
enum CompactionCommitError {
    #[error("{0}")]
    CaptureFailed(#[source] grapt_store::artifact::CaptureError),
    #[error("{0}")]
    GatewayFailed(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    DescriptorCommitFailed(#[from] descriptor_commit::DescriptorCommitError),
    #[error("summary capture bound invalid")]
    InvalidCaptureBound,
    #[error("summary capture was truncated")]
    TruncatedSummary,
    #[error("provider compaction capture bound invalid")]
    InvalidProviderCaptureBound,
    #[error("provider compaction capture was truncated")]
    TruncatedProviderSummary,
    #[error("retained byte count overflowed")]
    RetainedByteOverflow,
    #[error("context window identity invalid")]
    InvalidWindowId,
    #[error("context epoch exhausted")]
    EpochExhausted,
    #[error("retention policy invalid")]
    InvalidRetentionPolicy,
    #[error("compaction descriptor refused: {0:?}")]
    DescriptorRefused(grapt_types::ContextFailure),
    #[error("descriptor event identity: {0}")]
    InvalidDescriptorEvent(#[source] grapt_types::IdError),
    #[error("compaction recent projection failed: {0}")]
    InvalidRecentText(#[from] recent::RecentProjectionError),
}

impl From<CompactionCommitError> for CompactionFailure {
    fn from(error: CompactionCommitError) -> Self {
        Self::commit_failed(error)
    }
}

#[cfg(test)]
mod settle_tests {
    use super::*;

    #[test]
    fn requested_compaction_keeps_both_write_failures() -> Result<(), Box<dyn std::error::Error>> {
        use grapt_session::inbox::InboxError;
        use std::error::Error;

        let commit = CompactionFailure::from(CompactionCommitError::from(
            descriptor_commit::DescriptorCommitError::CommitFailed(rusqlite::Error::InvalidQuery),
        ));
        let write = CompactionSettlementError::WriteFailed(InboxError::Sqlite(
            rusqlite::Error::QueryReturnedNoRows,
        ));
        let result = finish_requested(Ok(commit), Err(write));
        let Ok(Err(failure)) = result else {
            return Err("expected requested compaction to fail".into());
        };
        assert_eq!(
            failure.to_string(),
            "history compaction failed: requested compaction failed and could not settle: \
             sqlite: Query returned no rows"
        );
        let CompactionFailure::SettlementFailed { ref prior, .. } = failure else {
            return Err("runtime lost the settlement failure".into());
        };
        assert!(matches!(**prior, CompactionFailure::CommitFailed(_)));
        assert!(matches!(
            prior
                .source()
                .and_then(|error| error.downcast_ref::<CompactionCommitError>()),
            Some(CompactionCommitError::DescriptorCommitFailed(
                descriptor_commit::DescriptorCommitError::CommitFailed(
                    rusqlite::Error::InvalidQuery
                )
            ))
        ));
        assert!(matches!(
            failure
                .source()
                .and_then(|error| error.source())
                .and_then(|error| error.downcast_ref::<CompactionSettlementError>()),
            Some(CompactionSettlementError::WriteFailed(InboxError::Sqlite(
                rusqlite::Error::QueryReturnedNoRows
            )))
        ));
        Ok(())
    }

    #[test]
    fn compaction_commit_failure_keeps_the_exclusive_job_cause(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use grapt_store::gateway::GatewayError;
        use std::error::Error;
        use std::sync::atomic::{AtomicBool, Ordering};

        let fixture =
            crate::application::test_gateway::TestGateway::start(EventStore::open_in_memory()?)?;
        let gateway = fixture.gateway();
        let entered = Arc::new(AtomicBool::new(false));
        let job_entered = Arc::clone(&entered);
        let result: Result<(), GatewayError> = gateway.exclusive_blocking(move |_| {
            job_entered.store(true, Ordering::Relaxed);
            panic!("fixture exclusive job panicked");
        });
        let refusal = result
            .err()
            .ok_or("the gateway suppressed the exclusive job panic")?;
        assert!(entered.load(Ordering::Relaxed));
        assert_eq!(refusal, GatewayError::ExclusivePanicked);
        let reason = refusal.to_string();
        let failure = CompactionFailure::from(CompactionCommitError::from(refusal));
        let commit = failure
            .source()
            .and_then(|cause| cause.downcast_ref::<CompactionCommitError>())
            .ok_or("runtime lost the commit error")?;
        assert!(matches!(
            commit,
            CompactionCommitError::GatewayFailed(GatewayError::ExclusivePanicked)
        ));
        assert_eq!(
            commit
                .source()
                .and_then(|cause| cause.downcast_ref::<GatewayError>()),
            Some(&GatewayError::ExclusivePanicked)
        );
        assert_eq!(commit.to_string(), reason);
        Ok(())
    }

    /// Pre-commit `DidNotFit` and `Unfittable` publish nothing: an interrupt
    /// before publication settles as an interruption, while an uninterrupted
    /// pre-commit failure still records trim recovery for the next input.
    #[test]
    fn pre_commit_did_not_fit_and_unfittable_keep_trim_without_publishing() -> Result<(), String> {
        let did_not_fit = || CompactionFailure::DidNotFit {
            reason: "still over the ceiling".to_owned(),
        };
        let unfittable = || CompactionFailure::Unfittable {
            reason: "protected minimum exceeds window".to_owned(),
        };
        let mut recovery = crate::continuation::compaction_recovery::Session::new(
            crate::continuation::compaction_recovery::Registry::default(),
            "ses_post_compact_interrupt"
                .parse()
                .map_err(|_| "session")?,
            "msg_post_compact_first".parse().map_err(|_| "input")?,
        );
        // Uninterrupted pre-commit failure records recovery without publishing.
        record_outcome(
            &recovery,
            (&Err(did_not_fit()), false),
            None,
            CompactionTrigger::PolicyThreshold,
            None,
        );
        assert!(matches!(
            settle(Err(did_not_fit()), false, Some(InterruptionSource::User)),
            Err(InterruptionSource::User)
        ));
        recovery.promote_input(&"msg_post_compact_next".parse().map_err(|_| "next")?);
        assert!(recovery.trim_requested(), "the next input lost its trim");
        // Unfittable also keeps trim recovery eligible for the next prompt.
        record_outcome(
            &recovery,
            (&Err(unfittable()), false),
            None,
            CompactionTrigger::PolicyThreshold,
            None,
        );
        recovery.promote_input(&"msg_post_compact_third".parse().map_err(|_| "third")?);
        assert!(
            recovery.trim_requested(),
            "unfittable must keep trim recovery eligible for the next input"
        );
        // A run that kept the prior context published nothing: it clears no
        // recovery and an interrupt during it is the Step's interruption.
        let kept = (&Ok(()), false);
        record_outcome(
            &recovery,
            kept,
            None,
            CompactionTrigger::ContextOverflow,
            None,
        );
        assert!(
            recovery.trim_requested(),
            "a kept prior context cleared the trim"
        );
        let interrupted = settle(Ok(()), false, Some(InterruptionSource::User));
        assert!(matches!(interrupted, Err(InterruptionSource::User)));
        Ok(())
    }

    #[test]
    fn an_interrupt_after_publication_does_not_disown_the_published_descriptor() {
        assert!(
            matches!(
                settle(Ok(()), true, Some(InterruptionSource::User)),
                Ok(Ok(()))
            ),
            "a published compaction was reported as interrupted"
        );
        assert!(matches!(
            settle(
                Err(failed("summary cancelled before publication")),
                false,
                Some(InterruptionSource::User)
            ),
            Err(InterruptionSource::User)
        ));
        assert!(matches!(
            settle(
                Err(CompactionFailure::NoProgress {
                    reason: "no progress".to_owned()
                }),
                false,
                None
            ),
            Ok(Err(CompactionFailure::NoProgress { .. }))
        ));
        assert!(summary_call::warm_no_progress_retries_cold(
            true,
            retained::SummaryPlan::Warm,
            CompactionTrigger::StructuralBound
        ));
        assert!(!summary_call::warm_no_progress_retries_cold(
            true,
            retained::SummaryPlan::Warm,
            CompactionTrigger::UserRequested
        ));
        assert!(!summary_call::warm_no_progress_retries_cold(
            false,
            retained::SummaryPlan::Warm,
            CompactionTrigger::StructuralBound
        ));
        assert!(!summary_call::warm_no_progress_retries_cold(
            true,
            retained::SummaryPlan::ColdWarmOverBudget,
            CompactionTrigger::StructuralBound
        ));
    }

    /// After a refused body only a summary that failed for its size leaves
    /// the trimmed retry to recover; an authentication, quota or usage limit
    /// and a source failure are reported as they are.
    #[test]
    fn only_size_failures_keep_the_prior_context() {
        let shape = || failed("summary provider operation failed");
        let none = CompactionFailure::NoProgress {
            reason: "it was empty".to_owned(),
        };
        assert!(provider_call::size_bound(&shape(), Some(Cause::Context)));
        assert!(provider_call::size_bound(&none, None));
        for cause in [
            Cause::Authentication,
            Cause::Quota,
            Cause::UsageLimit { reset: None },
            Cause::Transient,
            Cause::Other,
        ] {
            assert!(
                !provider_call::size_bound(&shape(), Some(cause)),
                "{cause:?}"
            );
            assert!(!provider_call::size_bound(&none, Some(cause)), "{cause:?}");
        }
        let source = CompactionFailure::failed_source(std::io::Error::other("unreadable"));
        assert!(!provider_call::size_bound(&source, Some(Cause::Context)));
        let unfittable = CompactionFailure::Unfittable {
            reason: "protected minimum exceeds window".to_owned(),
        };
        assert!(!provider_call::size_bound(
            &unfittable,
            Some(Cause::Context)
        ));
        assert!(!committed(&Err(unfittable)));
        assert!(!committed(&Err(CompactionFailure::DidNotFit {
            reason: "rebuilt does not fit".to_owned(),
        })));
        assert!(committed(&Ok(())));
    }

    /// A compaction is judged on the wire before it commits: a summary whose
    /// escapes encode larger than the history it replaces grows the request
    /// though it is fewer local units, and so does a provider item larger
    /// than that history; a plain shorter summary does not.
    #[test]
    fn a_compaction_that_encodes_larger_on_the_wire_grows_the_request() -> Result<(), String> {
        let model = crate::production::tests::projection_targets(ProtocolFamily::OpenAiResponses)?
            .issue()
            .map_err(|error| error.to_string())?
            .model_ref()
            .clone();
        let envelope = ProviderRequest::OpenAiResponses(grapt_provider::OpenAiResponsesRequest {
            model: model.clone(),
            input: Vec::new(),
            prompt_cache_key: None,
            max_output_tokens: None,
            tools: Vec::new(),
            web_search: None,
            tool_choice: None,
        });
        let message =
            |role, content: String| CodexInputItem::Message(InputMessage { role, content });
        let replaced = [message(MessageRole::User, "h".repeat(1_000))];
        let escaped = [message(MessageRole::Assistant, "\"\n".repeat(450))];
        let plain = [message(MessageRole::Assistant, "s".repeat(500))];
        let state = serde_json::json!({"kind": "openai-compaction-v1", "binding": vec![0u8; 32],
            "item": {"type": "compaction", "id": "cmp_wire", "encrypted_content": "c".repeat(4_000)}});
        let native = [CodexInputItem::ProviderReplay(
            grapt_provider::ProviderReplay::restore(
                model.provider().clone(),
                model.model().clone(),
                model.variant().cloned(),
                &state.to_string(),
            )
            .map_err(|error| error.to_string())?,
        )];
        let units =
            |items: &[CodexInputItem]| super::admission::units(items).map_err(|e| format!("{e:?}"));
        assert!(units(&escaped)? < units(&replaced)?);
        let encoding = grapt_provider::RequestEncoding::default();
        let grows = |rebuilt: &[CodexInputItem]| {
            provider_call::wire_sizes(&encoding, &envelope, &replaced, rebuilt)
                .map(|(after, before)| after >= before)
                .map_err(|e| e.to_string())
        };
        assert!(grows(&escaped)? && grows(&native)? && !grows(&plain)?);
        Ok(())
    }

    #[test]
    fn shorter_prefix_retries_and_keeps_verified_evidence() -> Result<(), Box<dyn std::error::Error>>
    {
        use crate::continuation::tests::{original_users::fixture_preparation, Fixture};
        use provider_call::Judged;

        let fixture = Fixture::new("prefix-evidence")?;
        let id = CompactionId::new("cmp_retry").ok_or("id")?;
        let mut prepared =
            fixture_preparation(&fixture, &"msg_current".parse()?, id, 9, vec![], "summary");
        prepared.selection.preserved_prefix_until = Some(6);
        let mut evidence = Some(VerifiedEvidenceSnapshot {
            version: 1,
            rendered: "verified excerpt".to_owned(),
            items: Vec::new(),
        });
        let mut trials = Vec::new();
        let (_, result) = provider_call::judge_text_with_optional_evidence(
            prepared,
            &mut evidence,
            |cut, ev| {
                let until = cut.selection.preserved_prefix_until;
                trials.push((until, ev.is_some()));
                Ok(if until == Some(6) {
                    Judged::Keep("too large".into())
                } else {
                    Judged::Commit(None)
                })
            },
            |mut cut| {
                cut.selection.preserved_prefix_until = Some(3);
                Ok(cut)
            },
        )?;
        assert_eq!(trials, [(Some(6), true), (Some(6), false), (Some(3), true)]);
        assert!(matches!(result, Judged::Commit(_)) && evidence.is_some());
        Ok(())
    }

    #[test]
    fn optional_evidence_drops_on_tight_fit_and_capture_overflow_is_non_fatal(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut evidence = Some(VerifiedEvidenceSnapshot {
            version: 1,
            rendered: "verified excerpt".to_owned(),
            items: Vec::new(),
        });
        let mut calls = 0usize;
        let judged = provider_call::judge_optional_evidence(&mut evidence, |ev| {
            calls += 1;
            if ev.is_some() {
                Ok(provider_call::Judged::Unfit(CompactionFailure::DidNotFit {
                    reason: "tight with evidence".to_owned(),
                }))
            } else {
                Ok(provider_call::Judged::Commit(Some((900, 100))))
            }
        })?;
        assert_eq!(calls, 2);
        assert!(evidence.is_none());
        assert!(matches!(
            judged,
            provider_call::Judged::Commit(Some((900, 100)))
        ));

        let dir = tempfile::tempdir()?;
        let artifacts = FilesystemArtifactStore::open(
            dir.path().join("artifacts"),
            b"ev-nonfatal-key".to_vec(),
            Box::new(grapt_store::SystemClock),
        )?;
        let session: SessionId = "ses_ev_nonfatal".parse()?;
        let id = CompactionId::new("cmp_nonfatal").ok_or("compaction id")?;
        let huge = VerifiedEvidenceSnapshot {
            version: 1,
            rendered: "x".repeat(20_000),
            items: Vec::new(),
        };
        assert_eq!(
            descriptor_commit::capture_optional_evidence(&artifacts, &session, &id, Some(&huge)),
            (None, 0)
        );
        Ok(())
    }
}
