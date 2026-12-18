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
    /// The smallest encoded body the serving target refused for its size,
    /// which a gateway can hold below the model window.
    pub(super) body_limit: Option<u64>,
    /// A size failure before a restart owes this input a trimmed retry, and
    /// nothing in memory names the bound it broke: the window, or a smaller
    /// body limit no longer observed. Fitting the window proves nothing.
    pub(super) unmeasured_size_recovery: bool,
    /// The serving target and encoded body of the last admitted request,
    /// kept only while that target holds a body limit.
    pub(super) sent_body: Option<(crate::continuation::compaction_recovery::BodyTarget, u64)>,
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
            // No summary extends a trimmed request, but if it still
            // overflows, the cold summary that follows is sized against it.
            self.diagnosis
                .record_sizing(
                    request,
                    boundary.history_start,
                    (
                        std::mem::take(&mut boundary.overlay),
                        std::mem::take(&mut boundary.mail),
                    ),
                )
                .map_err(|failure| {
                    refusal(format!(
                        "trimmed request sizing snapshot failed: {failure:?}"
                    ))
                })?;
            return Ok(None);
        }
        self.diagnosis
            .record_request(request, boundary.history_start)
            .map_err(|failure| {
                refusal(format!(
                    "coding request admission snapshot failed: {failure:?}"
                ))
            })?;
        self.diagnosis.record_overlay(
            std::mem::take(&mut boundary.overlay),
            std::mem::take(&mut boundary.mail),
        );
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
        let confirmed = durable.confirmed.as_ref().ok().copied().flatten();
        self.accept_sent_body(context, confirmed);
        self.admit_at(planned, durable, budget, encoding)
    }

    /// The last admitted request was answered with `confirmed` usage: where
    /// the provider reported it, a body limit its target held at or below
    /// that request's size no longer describes the target. An answer that
    /// reports neither input nor context usage confirms nothing.
    pub(super) fn accept_sent_body(
        &mut self,
        context: &PlanContext,
        confirmed: Option<admission::ConfirmedUsage>,
    ) {
        let (Some((target, bytes)), PlanContext::Durable(continuation)) =
            (self.sent_body.take(), context)
        else {
            return;
        };
        if confirmed.is_some_and(|usage| usage.input.is_some() || usage.context.is_some()) {
            continuation.body_accepted(&target, bytes);
        }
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
        let judged = self.judged_size(estimate, |estimate| {
            Ok(match estimate.basis {
                admission::EstimateBasis::Provisional => {
                    admission::densest(&planned.request, admission::estimate(&planned.request)?)
                }
                _ => admission::densest(&planned.request, estimate.tokens),
            })
        })?;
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
        if self.ceiling_reached(judged, context_usage, budget) {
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
    /// count decides, and its usage calibrates the next one. `densest` gives
    /// that bound for an estimated or provisional count.
    fn judged_size(
        &self,
        estimate: admission::Estimate,
        densest: impl FnOnce(&admission::Estimate) -> Result<u64, grapt_types::ContextFailure>,
    ) -> Result<u64, grapt_types::ContextFailure> {
        use crate::continuation::admission::EstimateBasis;
        if self.compactable_items != 0 {
            return Ok(estimate.tokens);
        }
        match estimate.basis {
            EstimateBasis::Estimated | EstimateBasis::Provisional => densest(&estimate),
            EstimateBasis::ConfirmedPrefix
            | EstimateBasis::Calibrated
            | EstimateBasis::StructuralWindow => Ok(estimate.tokens),
        }
    }

    /// The universal ceiling, judged on the provider's reported total for a
    /// retained context, else on this request's own judged size.
    fn ceiling_reached(&self, judged: u64, context_usage: Option<u64>, budget: u64) -> bool {
        self.compaction.auto
            && admission::auto_compact_reached(
                admission::ceiling_size(context_usage, judged.into()),
                budget,
                self.compaction.model_auto_compact_token_limit,
            )
    }

    /// Size optional agent mail against `request` by the count admission will
    /// judge it on: this target's confirmed prefix or calibration, not raw
    /// bytes, which read several times the tokens a provider charges. `None`
    /// while a trim recovery sizes requests by their encoding instead.
    pub(super) fn mail_fit<'a>(
        &'a self,
        request: &ProviderRequest,
        target: &'a grapt_types::ResolvedModelTarget,
        context: Option<&'a grapt_types::RequestContextIdentity>,
        confirmed: Option<admission::ConfirmedUsage>,
        budget: u64,
    ) -> Result<Option<MailFit<'a>>, grapt_types::ContextFailure> {
        let input = confirmed.and_then(|usage| usage.input);
        let Some(sizing) = self.accounting.suffix_sizing(request, target, input)? else {
            return Ok(None);
        };
        Ok(Some(MailFit {
            admission: self,
            sizing,
            target,
            context,
            items: admission::input(request).len(),
            confirmed,
            reserve: admission::output_reserve(request, budget),
            budget,
        }))
    }
}

/// One planned request, measured once, against which each candidate run of
/// agent mail is judged as admission will judge the request that carries it.
pub(super) struct MailFit<'a> {
    admission: &'a ContextAdmission,
    sizing: admission::SuffixSizing,
    target: &'a grapt_types::ResolvedModelTarget,
    context: Option<&'a grapt_types::RequestContextIdentity>,
    items: usize,
    confirmed: Option<admission::ConfirmedUsage>,
    reserve: u32,
    budget: u64,
}

impl MailFit<'_> {
    /// Whether admission sends the request with `messages` appended as it
    /// is: within the history read bound, below the universal ceiling, and
    /// within the window beside the output reserve and headroom.
    pub(super) fn admits(&self, messages: &[String]) -> bool {
        self.sizing
            .with_messages(messages)
            .is_ok_and(|(estimate, densest)| {
                self.judged(estimate, self.items + messages.len(), |_| Ok(densest))
            })
    }

    /// Whether `messages` alone would carry the request past the history
    /// read bound, which no compaction of this request's size answers.
    pub(super) fn exceeds_read_bound(&self, messages: &[String]) -> bool {
        self.sizing.with_messages(messages).is_err()
    }

    /// Whether appending messages reaches a longer request the provider confirmed.
    pub(super) fn may_repeat_prior(&self, messages: &[String]) -> bool {
        self.sizing.may_repeat_prior(messages)
    }

    /// Whether admission sends `request` with `messages` appended at
    /// `start`, by the incremental count and then the exact count of the
    /// request as sent. A run long enough to repeat a longer request the
    /// provider confirmed goes to the exact count even when the incremental
    /// one, which leaves that confirmed prefix out, refuses it. `request`
    /// is left as it was.
    pub(super) fn admits_sent(
        &self,
        request: &mut ProviderRequest,
        start: usize,
        messages: &[String],
    ) -> bool {
        if !self.admits(messages) && !self.sizing.may_repeat_prior(messages) {
            return false;
        }
        let input = admission::input_mut(request);
        input.truncate(start);
        super::ProductPlan::append_mail(input, messages);
        let admitted = self.admits_request(request);
        admission::input_mut(request).truncate(start);
        admitted
    }

    /// The exact count for the request as it will be sent.
    pub(super) fn admits_request(&self, request: &ProviderRequest) -> bool {
        let input = self.confirmed.and_then(|usage| usage.input);
        self.admission
            .accounting
            .judge(request, self.target, input)
            .is_ok_and(|estimate| {
                self.judged(estimate, admission::input(request).len(), |estimate| {
                    Ok(match estimate.basis {
                        admission::EstimateBasis::Provisional => {
                            admission::densest(request, admission::estimate(request)?)
                        }
                        _ => admission::densest(request, estimate.tokens),
                    })
                })
            })
    }

    fn judged(
        &self,
        estimate: admission::Estimate,
        items: usize,
        densest: impl FnOnce(&admission::Estimate) -> Result<u64, grapt_types::ContextFailure>,
    ) -> bool {
        let Ok(judged) = self.admission.judged_size(estimate, densest) else {
            return false;
        };
        let context_usage = self
            .confirmed
            .filter(|_| {
                self.admission
                    .accounting
                    .context_retained(self.target, self.context, items)
            })
            .and_then(|usage| usage.context);
        !self
            .admission
            .ceiling_reached(judged, context_usage, self.budget)
            && admission::fits(judged, self.reserve, self.budget)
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
        drop_unsendable(request, boundary);
        let budget = budget.ok_or_else(|| refusal("context trim has no model budget".into()))?;
        let (limit, reserve) = self.trim_limit(request, budget);
        let before = encoding
            .estimate(request)
            .map_err(|error| refusal(error.to_string()))?;
        // After a restart nothing names the bound a size failure broke, and
        // the request that failed carried the same compacted context this
        // history projects now: one that merely fits the window resends it,
        // opaque compaction and summary included. It is projected toward half its
        // size and kept wherever that leaves it strictly smaller, even short
        // of half where instructions and tools dominate; if a gateway still
        // refuses it, that refusal records the limit for the next retry.
        let limit = if self.unmeasured_size_recovery {
            limit.min(before / 2)
        } else {
            limit
        };
        let window_floor = self.window_floor.take();
        if before <= limit && window_floor.is_none() {
            return Ok(false);
        }
        let after = if before > limit {
            let project = if self.unmeasured_size_recovery {
                crate::context_projection::shrink
            } else {
                crate::context_projection::trim
            };
            let trimmed = project(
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

    /// The estimate a trimmed request must come within, beside its output
    /// reserve, below the universal ceiling, any configured compaction limit
    /// and any body limit the serving target enforced; and that reserve.
    fn trim_limit(&self, request: &ProviderRequest, budget: u64) -> (u64, u64) {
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
            )
            // The estimate counts encoded bytes, so it bounds the body too.
            .min(self.body_limit.unwrap_or(u64::MAX).saturating_sub(1));
        (limit, reserve)
    }

    /// Size optional agent mail during trim recovery as [`Self::trim_request`]
    /// will size the request that carries it. `None` when that request has
    /// no projection, which trimming it then refuses in its own words.
    pub(super) fn trim_fit(
        &self,
        request: &ProviderRequest,
        boundary: &RequestBoundary,
        budget: u64,
        encoding: grapt_provider::RequestEncoding,
    ) -> Option<TrimFit> {
        let mut base = request.clone();
        let mut boundary = boundary.clone();
        drop_unsendable(&mut base, &mut boundary);
        let (limit, _) = self.trim_limit(&base, budget);
        let floor = crate::context_projection::floor(
            &base,
            boundary.history_start,
            boundary.protected_from,
            &boundary.trimmable_failed_users,
            crate::history_notices::CONTEXT_TRIM_LABEL,
            &encoding,
        )
        .ok()?;
        Some(TrimFit {
            base,
            boundary,
            floor,
            limit,
            encoding,
        })
    }
}

/// Encoded sizing sees what send carries: replays this protocol can never
/// send (a switched target's thinking) go here exactly as there, and the
/// boundary indexes follow the items they named.
fn drop_unsendable(request: &mut ProviderRequest, boundary: &mut RequestBoundary) {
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
}

/// One request in trim recovery, against which each candidate run of agent
/// mail is judged as trim recovery will project the request carrying it.
pub(super) struct TrimFit {
    base: ProviderRequest,
    boundary: RequestBoundary,
    /// The smallest projection trim reaches without mail: no projection
    /// carrying mail comes below it with that mail appended.
    floor: ProviderRequest,
    limit: u64,
    encoding: grapt_provider::RequestEncoding,
}

impl TrimFit {
    /// Whether trim recovery brings the request with `messages` appended
    /// within its limit and the history read bound. The floor rules a run
    /// out cheaply; only one it leaves is projected in full.
    pub(super) fn admits(&self, messages: &[String]) -> bool {
        let with = |request: &ProviderRequest| {
            let mut request = request.clone();
            super::ProductPlan::append_mail(admission::input_mut(&mut request), messages);
            request
        };
        let within = |request: &ProviderRequest| {
            self.encoding
                .estimate(request)
                .is_ok_and(|size| size <= self.limit)
        };
        let mut request = with(&self.base);
        if within(&request) {
            return !admission::exceeds_read_bound(&request);
        }
        if !within(&with(&self.floor)) {
            return false;
        }
        let fits = crate::context_projection::trim(
            &mut request,
            self.boundary.history_start,
            self.boundary.protected_from,
            &self.boundary.trimmable_failed_users,
            crate::history_notices::CONTEXT_TRIM_LABEL,
            &self.encoding,
            self.limit,
        )
        .is_ok_and(|trimmed| trimmed.is_some());
        fits && !admission::exceeds_read_bound(&request)
    }
}

pub(super) fn refusal(detail: String) -> PlanRefusal {
    PlanRefusal::new(detail, None)
}
