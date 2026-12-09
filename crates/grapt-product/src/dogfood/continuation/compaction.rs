use super::compaction_recovery::Cause;
use super::summarization::{SummaryPreparation, SUMMARY_INSTRUCTION};
use super::*;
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
mod fallback;
mod plans;
mod provider_call;
mod public_event;
mod summary_call;
use descriptor_commit::DescriptorCommit;
pub(in crate::dogfood) use summary_call::REFUSED_SUMMARY;

/// The most compaction items one provider compaction may commit.
pub(super) const MAX_COMPACTION_ITEMS: usize = 4;
/// The provider-compaction fallback when hosted search was on offer and the
/// response was anything but exactly one compaction item.
pub(super) const NOT_SINGLE_ITEM: &str = "compaction-response-not-single-item";
/// The most a provider compaction's items may serialize to together.
const MAX_COMPACTION_TOTAL_BYTES: usize = 256 * 1024;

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
}

/// What a compaction mints, timestamps and announces with.
pub(in crate::dogfood) struct CompactionAuthorities {
    pub(in crate::dogfood) feedback: super::super::session_status::RetryFeedback,
    pub(in crate::dogfood) ids: Arc<dyn IdAuthority + Send + Sync>,
    pub(in crate::dogfood) clock: Arc<dyn ClockAuthority + Send + Sync>,
    pub(in crate::dogfood) hub: Arc<grapt_api::u3a::DogfoodEventHub>,
}

pub(in crate::dogfood) struct ProductCompactor {
    feedback: super::super::session_status::RetryFeedback,
    hooks: Option<Arc<super::super::hooks::HookRuntime>>,
    continuation: DurableContinuation,
    prompt: String,
    call: ProviderCompactionCall,
    targets: Arc<dyn super::super::production::ProductTargetAuthority>,
    ids: Arc<dyn IdAuthority + Send + Sync>,
    clock: Arc<dyn ClockAuthority + Send + Sync>,
    admission_diagnosis: super::admission::DiagnosisSlot,
    hub: Arc<grapt_api::u3a::DogfoodEventHub>,
    /// `compaction.server_side`: an OpenAI Responses route compacts on the
    /// provider first.
    server_side: bool,
    /// The proactive ceiling admission compacts at: `None` when `auto` is
    /// off, else the configured token limit, if any, beside the 90% one.
    ceiling: Option<Option<u64>>,
    failure_cause: Option<Cause>,
    manual_instructions: Option<String>,
    /// The turn's own cache key, so a cold summary routes as the turns it
    /// summarizes do.
    routing_session: Option<grapt_provider::PromptCacheKey>,
}

impl std::fmt::Debug for ProductCompactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProductCompactor")
            .field("session", &self.continuation.session)
            .finish_non_exhaustive()
    }
}

impl ProductCompactor {
    pub(in crate::dogfood) fn new(
        continuation: DurableContinuation,
        prompt: String,
        call: ProviderCompactionCall,
        targets: Arc<dyn super::super::production::ProductTargetAuthority>,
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
            manual_instructions: None,
            routing_session: None,
        }
    }

    pub(in crate::dogfood) fn with_routing_session(
        mut self,
        key: grapt_provider::PromptCacheKey,
    ) -> Self {
        self.routing_session = Some(key);
        self
    }

    pub(in crate::dogfood) fn promote_input(
        &mut self,
        input: &MessageId,
    ) -> Result<(), grapt_runtime::InputContextError> {
        self.prompt = self.continuation.promote_input(input)?;
        let hub = self.hub.clone();
        let session = self.continuation.session.clone();
        let input = input.clone();
        if let Err(error) = crate::dogfood::read_projection::blocking(|| {
            self.continuation.gateway.exclusive_blocking(move |inbox| {
                crate::dogfood::input_events::publish_promoted(inbox, &hub, &session, &input);
            })
        }) {
            self.hub.invalidate_session_because(
                &self.continuation.session,
                &format!("promoted input publication is unavailable: {error}"),
            );
        }
        Ok(())
    }

    pub(in crate::dogfood) fn with_server_side(mut self, server_side: bool) -> Self {
        self.server_side = server_side;
        self
    }

    /// Judge a committed summary against the ceiling admission uses.
    pub(in crate::dogfood) fn with_ceiling(mut self, auto: bool, limit: Option<u64>) -> Self {
        self.ceiling = auto.then_some(limit);
        self
    }

    pub(in crate::dogfood) fn with_hooks(
        mut self,
        hooks: Arc<super::super::hooks::HookRuntime>,
    ) -> Self {
        self.hooks = Some(hooks);
        self
    }

    /// PreCompact, then the compaction itself.
    async fn run_with_pre_hook(
        &mut self,
        context: CompactionContext,
    ) -> Result<(), CompactionFailure> {
        use super::super::hooks::Event;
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
        use super::super::hooks::Event;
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

    pub(in crate::dogfood) async fn compact(
        &mut self,
        context: CompactionContext,
    ) -> Result<Result<(), CompactionFailure>, InterruptionSource> {
        let signal = context.cancellation.signal();
        let trigger = context.trigger;
        let interrupted = *signal.borrow();
        let settled = match interrupted {
            Some(by) => Err(by),
            None => {
                self.failure_cause = None;
                let result = self.run_with_pre_hook(context).await;
                // Sampled and recorded before PostCompact is awaited: an
                // interrupt during that hook cannot unrecord a committed
                // outcome or turn it into an interruption.
                let interrupted = *signal.borrow();
                if let Some(recovery) = &self.continuation.recovery {
                    record_outcome(recovery, &result, interrupted, trigger, self.failure_cause);
                }
                if committed(&result) {
                    self.post_compact().await;
                }
                settle(result, interrupted)
            }
        };
        if trigger == CompactionTrigger::UserRequested {
            return self.settle_requested(settled).await;
        }
        settled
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

    async fn run(&mut self, context: CompactionContext) -> Result<(), CompactionFailure> {
        if let Some(target) = self.call.alternate_target() {
            self.targets = self
                .targets
                .fallback_target(&target)
                .map_err(CompactionFailure::failed_source)?;
            self.server_side = crate::dogfood::compaction_config::CompactionSettings::default()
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
        let budget = self
            .targets
            .context_tokens()
            .ok_or_else(|| failed("selected model has no known context budget"))?;
        // Admission sends a repeating request uncompacted while it fits, so
        // reaching here means it no longer does: summarizing again would only
        // loop (CONTEXT-QUALITY-01 J04).
        if context.trigger != CompactionTrigger::UserRequested {
            if let Some(reason) = self
                .continuation
                .repeated_since_compaction()
                .map_err(CompactionFailure::failed_source)?
            {
                return Err(CompactionFailure::Repeated { reason });
            }
        }
        let server = if self.server_side
            && matches!(
                self.targets.protocol_family(),
                ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex
            ) {
            match self.server_compaction(&context, &id, budget).await? {
                provider_call::ServerAttempt::Committed => return Ok(()),
                provider_call::ServerAttempt::Fallback(outcome) => Some(outcome),
            }
        } else {
            None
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
        let cancel = context.cancellation.signal();
        // A provider compaction that was tried first made the first call.
        let (prepared, owner, plan) = self
            .summarize(&context, &id, budget, 1 + u32::from(server.is_some()))
            .await?;
        if cancel.borrow().is_some() {
            return Err(failed("summary cancelled before publication"));
        }
        let rebuilt = self.rebuilt_estimate(&prepared, &owner.text, trigger, budget)?;
        let mut prepared = prepared;
        prepared.selection.summary_plan = Some(plan);
        self.commit(
            id,
            step,
            prepared,
            CommittedSummary::Text(&owner.text),
            trigger,
            rebuilt.map(|(estimate, _)| estimate),
            server,
        )?;
        // The one guard: the descriptor is committed. If the context it left
        // is still at or above the proactive ceiling, or does not fit, the Step
        // stops with that error instead of compacting again at the next Step.
        if let Some((estimate, reserve)) = rebuilt {
            if !super::admission::fits(estimate, reserve, budget)
                || self.ceiling.is_some_and(|limit| {
                    super::admission::auto_compact_reached(Some(estimate), budget, limit)
                })
            {
                return Err(CompactionFailure::DidNotFit {
                    reason: format!(
                        "the compacted context is {estimate} tokens, still at or above the ceiling of a {budget}-token window"
                    ),
                });
            }
        }
        Ok(())
    }

    /// Grapt's own summary. A summary call the provider refuses as a context
    /// overflow is made again with less of the oldest history, as the
    /// prior-art compactors drop the oldest item and retry; a warm summary
    /// that returned valid text but did not shrink the context is made again
    /// cold and tool-free when admission needs compaction. The runtime bounds
    /// the calls. `calls` counts the calls already made.
    async fn summarize(
        &mut self,
        context: &CompactionContext,
        id: &CompactionId,
        budget: u64,
        mut calls: u32,
    ) -> Result<
        (
            SummaryPreparation,
            super::summary_owner::SummaryOwner,
            retained::SummaryPlan,
        ),
        CompactionFailure,
    > {
        let mut history = self.summary_history(budget);
        let mut retry = None;
        // A requested compaction can settle without a summary and let the
        // input run. The next admission still handles any actual overflow.
        let pressure = context.trigger != CompactionTrigger::UserRequested;
        loop {
            let (mut prepared, planned, plan) =
                self.planned_summary(id, budget, &mut history, retry.take())?;
            let can_retry = calls < plans::MAX_OVERFLOW_TRIES;
            let warm = plan == retained::SummaryPlan::Warm;
            match self.run_summary(context, id, planned).await {
                Ok(owner) if owner.text.len() < prepared.removed_bytes => {
                    return Ok((prepared, owner, plan));
                }
                Ok(owner) => {
                    let reason = "summary does not reduce retained context";
                    if !can_retry || !warm || !pressure || owner.rejection.is_some() {
                        return Err(CompactionFailure::NoProgress {
                            reason: reason.to_owned(),
                        });
                    }
                    crate::diagnostics::report(format!(
                        "session {}: compaction {id}: the warm summary made no progress ({reason}); retrying cold",
                        self.continuation.session
                    ));
                }
                Err(rejected)
                    if can_retry
                        && self.failure_cause == Some(Cause::Context)
                        && matches!(
                            rejected.failure,
                            CompactionFailure::Failed(_) | CompactionFailure::SourceFailed(_)
                        ) =>
                {
                    history -= history / 8;
                    let quoted = prepared
                        .requote(usize::try_from(history).unwrap_or(usize::MAX))
                        .map_err(CompactionFailure::failed_source)?;
                    if !quoted {
                        return Err(failed(
                            "the provider refused the summary as a context overflow and it cannot be made smaller",
                        ));
                    }
                    crate::diagnostics::report(format!(
                        "session {}: compaction {id}: the provider refused the summary as a context overflow; dropping the oldest history, call {} of {}",
                        self.continuation.session,
                        calls + 1,
                        plans::MAX_OVERFLOW_TRIES
                    ));
                }
                Err(rejected)
                    if can_retry
                        && rejected.truncated
                        && warm
                        && self.targets.protocol_family().is_anthropic() =>
                {
                    crate::diagnostics::report(format!(
                        "session {}: compaction {id}: the warm summary exhausted its output budget; retrying cold",
                        self.continuation.session
                    ));
                }
                Err(rejected) => return Err(rejected.failure),
            }
            calls += 1;
            retry = Some(prepared);
            self.failure_cause = None;
        }
    }

    /// The token estimate of the coding request the summary leaves, beside
    /// its reserve; `None` where no request is rebuilt to judge.
    fn rebuilt_estimate(
        &self,
        prepared: &SummaryPreparation,
        summary: &str,
        trigger: CompactionTrigger,
        budget: u64,
    ) -> Result<Option<(u64, u32)>, CompactionFailure> {
        if trigger == CompactionTrigger::StructuralBound {
            return Ok(None);
        }
        let rebuilt = prepared.rebuilt_input(summary);
        let estimate = self
            .admission_diagnosis
            .rebuilt_estimate(&rebuilt, budget)
            .map_err(|failure| {
                CompactionFailure::failed_source(AccountingError::Rebuilt(failure))
            })?;
        match estimate {
            Some(estimate) => Ok(Some(estimate)),
            // A requested compaction runs before its input's first
            // request was planned, so there is no snapshot to rebuild;
            // the next ordinary admission still judges the fit.
            None if trigger == CompactionTrigger::UserRequested => Ok(None),
            None => Err(failed("rebuilt coding request has no admission snapshot")),
        }
    }

    fn capture(&self, text: &str) -> Result<grapt_types::ArtifactRef, CompactionCommitError> {
        let bound = CaptureBound::new(retained::MAX_SUMMARY_BYTES, 4096)
            .ok_or(CompactionCommitError::InvalidCaptureBound)?;
        let artifact = self
            .continuation
            .artifacts
            .capture(
                std::io::Cursor::new(text.as_bytes()),
                bound,
                ArtifactKind::CapturedOutput,
                Sensitivity::Ordinary,
            )
            .map_err(CompactionCommitError::CaptureFailed)?;
        if !artifact.disposition().is_complete() {
            return Err(CompactionCommitError::TruncatedSummary);
        }
        Ok(artifact.reference().clone())
    }

    /// A provider compaction's retained item states: secret-bearing, never
    /// displayed, and bounded like the items they carry.
    fn capture_provider(
        &self,
        text: &str,
    ) -> Result<grapt_types::ArtifactRef, CompactionCommitError> {
        let bound = CaptureBound::new(retained::MAX_PROVIDER_SUMMARY_BYTES, 4096)
            .ok_or(CompactionCommitError::InvalidProviderCaptureBound)?;
        let artifact = self
            .continuation
            .artifacts
            .capture(
                std::io::Cursor::new(text.as_bytes()),
                bound,
                ArtifactKind::CapturedOutput,
                Sensitivity::SecretBearing,
            )
            .map_err(CompactionCommitError::CaptureFailed)?;
        if !artifact.disposition().is_complete() {
            return Err(CompactionCommitError::TruncatedProviderSummary);
        }
        Ok(artifact.reference().clone())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "one commit for both summary kinds keeps a single descriptor transaction"
    )]
    fn commit(
        &self,
        id: CompactionId,
        step: grapt_types::StepNumber,
        mut prepared: SummaryPreparation,
        summary: CommittedSummary<'_>,
        trigger: CompactionTrigger,
        rebuilt_estimate: Option<u64>,
        server: Option<retained::ServerOutcome>,
    ) -> Result<(), CompactionCommitError> {
        let (summary, text, summary_bytes) = match summary {
            CommittedSummary::Text(text) => (
                CompactionSummary::ClientReadable {
                    artifact: self.capture(text)?,
                },
                super::se_summary_notice(text),
                super::retained_users::labelled_summary(text, true).len(),
            ),
            CommittedSummary::Provider(provider) => {
                let artifact = self.capture_provider(&provider.envelope)?;
                prepared.selection.server = Some(retained::ServerOutcome::Committed {
                    items: provider.items,
                    bytes: provider.bytes,
                    input_tokens: provider.tokens.0,
                    output_tokens: provider.tokens.1,
                    ignored_text_bytes: provider.ignored_text_bytes,
                });
                (
                    CompactionSummary::ProviderBound {
                        artifact,
                        compatibility: provider.compatibility,
                    },
                    provider_notice(provider.items, provider.tokens),
                    provider.bytes,
                )
            }
        };
        if server.is_some() {
            prepared.selection.server = server;
        }
        let retained_bytes = prepared
            .retained_bytes
            .checked_add(summary_bytes)
            .ok_or(CompactionCommitError::RetainedByteOverflow)?;
        prepared.selection.admission =
            self.admission_diagnosis.matching(trigger).map(|diagnosis| {
                retained::AdmissionDiagnosis {
                    trigger: diagnosis.trigger,
                    estimate_basis: diagnosis.estimate_basis.name(),
                    estimate: diagnosis.estimate,
                    rebuilt_estimate,
                    budget: diagnosis.budget,
                    removed_bytes: prepared.removed_bytes,
                    retained_bytes,
                }
            });
        let selection = self.capture(&prepared.selection.encode().to_string())?;
        let window = ContextWindowId::new(self.ids.mint().as_str())
            .ok_or(CompactionCommitError::InvalidWindowId)?;
        let target_epoch = prepared
            .source_epoch
            .next()
            .ok_or(CompactionCommitError::EpochExhausted)?;
        let descriptor = CompactionDescriptor::new(CompactionDescriptorParts {
            id,
            source_session: self.continuation.session.clone(),
            source_epoch: prepared.source_epoch,
            target_window: window,
            target_epoch,
            trigger,
            retention_policy: RetentionPolicyVersion::new(retained::RETENTION_POLICY)
                .ok_or(CompactionCommitError::InvalidRetentionPolicy)?,
            summary,
            retained: RetainedHistory::DeterministicSelection {
                descriptor: selection.clone(),
            },
            baseline: selection.clone(),
            next_request: NextRequestRef::new(step, selection),
        })
        .map_err(CompactionCommitError::DescriptorRefused)?;
        let event: EventId = format!("evt_{}", self.ids.mint().as_str())
            .parse()
            .map_err(CompactionCommitError::InvalidDescriptorEvent)?;
        let commit = DescriptorCommit {
            session: self.continuation.session.clone(),
            event,
            clock: self.clock.clone(),
            descriptor,
            previous_generation: prepared.previous_generation,
            recent: prepared.recent,
            text,
            hub: self.hub.clone(),
        };
        crate::dogfood::read_projection::blocking(|| {
            self.continuation.gateway.exclusive_blocking(move |inbox| {
                commit.record(inbox).map_err(CompactionCommitError::from)
            })
        })?
    }
}

/// The public text of a provider compaction: the fact and its counts, never
/// its opaque content.
pub(in crate::dogfood) fn provider_notice(
    items: usize,
    tokens: (Option<u64>, Option<u64>),
) -> String {
    let count = |tokens: Option<u64>| {
        tokens.map_or_else(|| "unreported".to_owned(), |count| count.to_string())
    };
    format!(
        "[Compacted by the provider: {items} opaque item(s) from {} input tokens, {} output tokens. The history it covered is kept and recoverable with the history tool.]",
        count(tokens.0),
        count(tokens.1)
    )
}

/// Whether `result` published a descriptor: a summary that did not fit was
/// still committed.
fn committed(result: &Result<(), CompactionFailure>) -> bool {
    matches!(result, Ok(()) | Err(CompactionFailure::DidNotFit { .. }))
}

/// Record what a compaction left for the Session's next input. A committed
/// outcome is recorded whatever interrupted it; an unpublished one that was
/// interrupted says nothing against the compaction.
fn record_outcome(
    recovery: &super::compaction_recovery::Session,
    result: &Result<(), CompactionFailure>,
    interrupted: Option<InterruptionSource>,
    trigger: CompactionTrigger,
    transport: Option<Cause>,
) {
    if interrupted.is_some() && !committed(result) {
        return;
    }
    if result.is_ok() {
        recovery.succeeded();
    } else {
        recovery.failed(Cause::of_compaction(result, transport));
        if trigger != CompactionTrigger::UserRequested {
            recovery.report_failure();
        }
    }
}

/// A published descriptor is durable history, so an interrupt that arrives
/// during or after its commit cannot report the compaction as interrupted; the
/// next Step boundary observes the interrupt instead. Only an unpublished
/// compaction becomes the interruption.
fn settle(
    result: Result<(), CompactionFailure>,
    interrupted: Option<InterruptionSource>,
) -> Result<Result<(), CompactionFailure>, InterruptionSource> {
    match interrupted {
        Some(by) if !committed(&result) => Err(by),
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
            crate::dogfood::test_gateway::TestGateway::start(EventStore::open_in_memory()?)?;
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

    /// An interrupt that lands once a summary that did not fit is committed,
    /// as one during PostCompact does, keeps the committed outcome and the
    /// trim it owes the next input.
    #[test]
    fn an_interrupt_after_a_committed_did_not_fit_keeps_its_outcome_and_trim() -> Result<(), String>
    {
        let did_not_fit = || CompactionFailure::DidNotFit {
            reason: "still over the ceiling".to_owned(),
        };
        let mut recovery = super::super::compaction_recovery::Session::new(
            super::super::compaction_recovery::Registry::default(),
            "ses_post_compact_interrupt"
                .parse()
                .map_err(|_| "session")?,
            "msg_post_compact_first".parse().map_err(|_| "input")?,
        );
        record_outcome(
            &recovery,
            &Err(did_not_fit()),
            Some(InterruptionSource::User),
            CompactionTrigger::PolicyThreshold,
            None,
        );
        assert!(matches!(
            settle(Err(did_not_fit()), Some(InterruptionSource::User)),
            Ok(Err(CompactionFailure::DidNotFit { .. }))
        ));
        recovery.promote_input(&"msg_post_compact_next".parse().map_err(|_| "next")?);
        assert!(recovery.trim_requested(), "the next input lost its trim");
        Ok(())
    }

    #[test]
    fn an_interrupt_after_publication_does_not_disown_the_published_descriptor() {
        assert!(
            matches!(settle(Ok(()), Some(InterruptionSource::User)), Ok(Ok(()))),
            "a published compaction was reported as interrupted"
        );
        assert!(matches!(
            settle(
                Err(failed("summary cancelled before publication")),
                Some(InterruptionSource::User)
            ),
            Err(InterruptionSource::User)
        ));
        assert!(matches!(
            settle(
                Err(CompactionFailure::NoProgress {
                    reason: "no progress".to_owned()
                }),
                None
            ),
            Ok(Err(CompactionFailure::NoProgress { .. }))
        ));
    }
}
