//! Context admission, compaction threshold checks, and bounded request sizing
//! for a `ProductPlan`.

use grapt_provider::ProviderRequest;
use grapt_runtime::provider_source::ContextAdmissionRefusal;
use grapt_runtime::{PlanRefusal, PlannedAttempt};

use super::{PlanContext, RequestBoundary};
use crate::continuation::admission;

/// Context sizing, compaction policy, and trim recovery state owned by one
/// execution plan.
#[derive(Default)]
pub(super) struct ContextAdmission {
    pub(super) accounting: crate::continuation::admission::Accounting,
    pub(super) diagnosis: crate::continuation::admission::DiagnosisSlot,
    pub(super) trim_feedback: Option<crate::application::context_trim_notice::TrimFeedback>,
    trimmed_request: bool,
    pub(super) durable_trim_recovery: bool,
    /// How many items this request carries that compaction could remove:
    /// earlier inputs before the current one, and model outputs, replays and
    /// tool results from any turn or step. With none, it has nothing to do.
    pub(super) compactable_items: usize,
    /// Where this request's history starts when a trimmed retry reads from
    /// the newest window the read bounds serve; what lies before is omitted.
    pub(super) window_floor: Option<grapt_types::EventSeq>,
    /// The Session's `compaction` config: threshold on/off and headroom.
    pub(super) compaction: grapt_extensions::compaction_config::CompactionSettings,
}

impl ContextAdmission {
    pub(super) fn prepare_request(
        &mut self,
        encoding: grapt_provider::RequestEncoding,
        recovery: bool,
    ) {
        // Ordinary admission retains its conservative byte charge. Encoded
        // sizing belongs to the explicit recovery after unusable compaction.
        self.accounting
            .set_recovery_encoding(recovery.then(|| encoding.clone()));
        self.diagnosis.record_encoding(encoding);
    }

    pub(super) fn begin_plan(&mut self) {
        self.diagnosis.clear();
    }

    pub(super) fn admitted(&mut self, attempt: &grapt_types::PhysicalAttemptId) {
        self.accounting.admitted(attempt);
        self.diagnosis.sent();
    }

    pub(super) fn finalize_request(
        &mut self,
        request: &mut ProviderRequest,
        boundary: &mut RequestBoundary,
        context: Option<grapt_types::RequestContextIdentity>,
        trim_requested: bool,
        budget: Option<u64>,
        encoding: grapt_provider::RequestEncoding,
    ) -> Result<Option<grapt_types::RequestContextIdentity>, PlanRefusal> {
        if self.trim_request(request, boundary, trim_requested, budget, encoding.clone())? {
            if let Ok(bytes) = encoding.wire_bytes(request) {
                self.diagnosis.record_wire_bytes(bytes);
            }
            self.diagnosis.discard_partial_projection();
            return Ok(None);
        }
        self.diagnosis
            .record_request(request, boundary.history_start)
            .map_err(|failure| {
                refusal(format!(
                    "coding request admission snapshot failed: {failure:?}"
                ))
            })?;
        Ok(context)
    }

    pub(super) fn admit(
        &mut self,
        context: &PlanContext,
        planned: &PlannedAttempt,
        budget: Option<u64>,
        encoding: grapt_provider::RequestEncoding,
    ) -> Result<Option<grapt_types::CompactionTrigger>, ContextAdmissionRefusal> {
        // Admission's durable reads share one snapshot; the rest judges this
        // plan's own request.
        let durable = match context {
            PlanContext::Durable(continuation) => {
                let attempt = self.accounting.previous_attempt().cloned();
                continuation.read_for_context_admission(move |reader| {
                    Ok(DurableAdmission {
                        confirmed: attempt
                            .map(|attempt| reader.confirmed_usage(&attempt))
                            .transpose(),
                        compactable: compactable_at(reader),
                    })
                })?
            }
            PlanContext::Transient(_) => DurableAdmission {
                confirmed: Ok(None),
                compactable: Ok(true),
            },
        };
        self.admit_at(planned, durable, budget, encoding)
    }

    fn admit_at(
        &mut self,
        planned: &PlannedAttempt,
        durable: DurableAdmission,
        budget: Option<u64>,
        encoding: grapt_provider::RequestEncoding,
    ) -> Result<Option<grapt_types::CompactionTrigger>, ContextAdmissionRefusal> {
        use crate::continuation::admission;
        let budget = budget.ok_or(grapt_types::ContextFailure::CompactionFailed)?;
        let confirmed = durable
            .confirmed
            .map_err(ContextAdmissionRefusal::confirmed_usage_unavailable)?;
        // A compacted/rebuilt context no longer contains the old request;
        // its pre-compaction usage must not trigger another compaction.
        let context_usage = confirmed
            .filter(|_| !self.trimmed_request)
            .filter(|_| self.accounting.previous_context_is_retained(planned))
            .and_then(|usage| usage.context);
        let mut estimate = self.accounting.estimate(
            &planned.request,
            planned.authority.model(),
            confirmed.and_then(|usage| usage.input),
        )?;
        if self.trimmed_request {
            estimate.tokens = encoding
                .estimate(&planned.request)
                .map_err(|_| grapt_types::ContextFailure::CompactionFailed)?;
            estimate.basis = admission::EstimateBasis::Estimated;
        }
        // Both the ceiling and the window judge this one size.
        let judged = self.judged_size(&planned.request, estimate)?;
        self.accounting.record_context(planned.context.as_ref());
        self.diagnosis
            .record_calibration(self.accounting.calibration_for(planned.authority.model()));
        self.diagnosis
            .record_tokens(estimate.tokens, confirmed.and_then(|usage| usage.input));
        let trigger = grapt_types::CompactionTrigger::PolicyThreshold;
        self.diagnosis.record(admission::AdmissionDiagnosis {
            trigger,
            estimate_basis: estimate.basis,
            // The number the threshold was judged on.
            estimate: judged,
            budget,
        });
        // Universal ceiling: old auto/suppression settings cannot admit more
        // work past it. The compactor reports repetition/recovery refusals.
        //
        // When the previous request's context is retained but its provider
        // reported no usage, judge the ceiling on this request's local estimate:
        // otherwise a provider that omits usage leaves 90% of the window
        // unreachable and the Session runs until the provider overflows.
        if self.compaction.auto
            && admission::auto_compact_reached(
                admission::ceiling_size(context_usage, judged.into()),
                budget,
                self.compaction.model_auto_compact_token_limit,
            )
        {
            return Ok(Some(trigger));
        }
        let reserve = admission::output_reserve(&planned.request, budget);
        // Compacting again with nothing new since the last compaction would
        // only re-summarize its summary, and so would compacting history whose
        // every call repeats what the last compaction summarized (the reread
        // loop of CONTEXT-QUALITY-01 J04). The threshold then only decides
        // when to compact, as the oracle's is: the request goes out while it
        // fits the model's window, and only a request that does not still
        // asks to compact, which then fails as no progress.
        if !durable.compactable? {
            return Ok((!admission::fits(judged, reserve, budget)).then_some(trigger));
        }
        // `compaction.auto: false` turns off the proactive ceiling above; a
        // request that cannot fit the window still compacts, as the provider's
        // own overflow would make it, and so do a structural bound and a
        // requested compaction.
        //
        // One honest size guards the window: the request at this target's
        // observed ratio, the count the provider charges for the same bytes. A
        // margin here compacted a Session at about half its real usage and
        // refused a summary that fit. An under-count instead reaches the
        // provider's own overflow classification, which the Step recovers with
        // its single bounded rebuild.
        Ok((!admission::fits(judged, reserve, budget)).then_some(trigger))
    }

    /// Compaction cannot shrink a request with nothing compactable, so
    /// refusing it is final. Until this target reports its own usage, a byte
    /// bound, or another target's ratio, only proves it too large when even
    /// the densest tokenizer could not fit it; otherwise the provider's own
    /// count decides, and its usage calibrates the next one.
    fn judged_size(
        &self,
        request: &ProviderRequest,
        estimate: crate::continuation::admission::Estimate,
    ) -> Result<u64, grapt_types::ContextFailure> {
        use crate::continuation::admission::{self, EstimateBasis};
        if self.compactable_items != 0 {
            return Ok(estimate.tokens);
        }
        Ok(match estimate.basis {
            EstimateBasis::Estimated => admission::densest(request, estimate.tokens),
            EstimateBasis::Provisional => {
                admission::densest(request, admission::estimate(request)?)
            }
            EstimateBasis::ConfirmedPrefix
            | EstimateBasis::Calibrated
            | EstimateBasis::StructuralWindow => estimate.tokens,
        })
    }
}

/// What context admission reads from the Session's durable history.
struct DurableAdmission {
    confirmed: Result<
        Option<crate::continuation::admission::ConfirmedUsage>,
        crate::continuation::admission::ConfirmedUsageError,
    >,
    /// Whether anything new since the last compaction could be compacted;
    /// its read failure counts only where admission asks.
    compactable: Result<bool, grapt_types::ContextFailure>,
}

fn compactable_at(
    continuation: &crate::continuation::ContinuationRead<'_, '_>,
) -> Result<bool, grapt_types::ContextFailure> {
    Ok(continuation
        .compactable_since_compaction()
        .map_err(|_| grapt_types::ContextFailure::CompactionFailed)?
        && continuation
            .repeated_since_compaction()
            .map_err(|_| grapt_types::ContextFailure::CompactionFailed)?
            .is_none())
}

impl ContextAdmission {
    pub(super) fn trim_request(
        &mut self,
        request: &mut ProviderRequest,
        boundary: &mut RequestBoundary,
        trim_requested: bool,
        budget: Option<u64>,
        encoding: grapt_provider::RequestEncoding,
    ) -> Result<bool, PlanRefusal> {
        self.trimmed_request = false;
        if !trim_requested {
            return Ok(false);
        }
        // Encoded sizing sees what send carries: replays this protocol can
        // never send (a switched target's thinking) go here exactly as there,
        // and the boundary indexes follow the items they named.
        let removed = grapt_provider::drop_foreign_replays(request);
        let shift = |index: usize| index - removed.partition_point(|at| *at < index);
        boundary.history_start = shift(boundary.history_start);
        boundary.protected_from = shift(boundary.protected_from);
        boundary.trimmable_failed_users = boundary
            .trimmable_failed_users
            .iter()
            .filter(|index| removed.binary_search(index).is_err())
            .map(|index| shift(*index))
            .collect();
        let budget = budget.ok_or_else(|| refusal("context trim has no model budget".into()))?;
        let reserve = u64::from(admission::output_reserve(request, budget));
        let limit = budget
            .saturating_sub(reserve)
            .saturating_sub(admission::HEADROOM)
            .saturating_sub(1)
            .min(
                budget
                    .saturating_mul(9)
                    .saturating_div(10)
                    .saturating_sub(1),
            )
            .min(
                self.compaction
                    .model_auto_compact_token_limit
                    .unwrap_or(u64::MAX)
                    .saturating_sub(1),
            );
        let before = encoding
            .estimate(request)
            .map_err(|error| refusal(error.to_string()))?;
        let window_floor = self.window_floor.take();
        if before <= limit && window_floor.is_none() {
            return Ok(false);
        }
        let after = if before > limit {
            let trimmed = crate::context_projection::trim(
                request,
                boundary.history_start,
                boundary.protected_from,
                &boundary.trimmable_failed_users,
                crate::history_notices::CONTEXT_TRIM_LABEL,
                &encoding,
                limit,
            )
            .map_err(|error| refusal(error.to_string()))?;
            // What no trim can shrink (history the last compaction kept
            // verbatim beside its summary) goes to admission untrimmed, so
            // compaction runs again instead of this input being refused, and
            // every input after it, for as long as the Session lives.
            let Some(after) = trimmed else {
                return Ok(false);
            };
            after
        } else {
            before
        };
        let estimate = grapt_session::notice::ContextEstimate {
            before,
            after,
            output_reserve: reserve,
            budget,
        };
        if let Some(feedback) = &self.trim_feedback {
            feedback
                .record(estimate, window_floor)
                .map_err(|error| refusal(error.to_string()))?;
            self.trim_feedback = None;
        }
        self.trimmed_request = true;
        Ok(true)
    }
}

pub(super) fn refusal(detail: String) -> PlanRefusal {
    PlanRefusal::new(detail, None)
}
