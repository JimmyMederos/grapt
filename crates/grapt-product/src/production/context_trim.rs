//! Context admission, compaction threshold checks, and bounded request sizing
//! for a `ProductPlan`.

mod trim_fit;
use trim_fit::{drop_unsendable, envelope_fills, floor_exceeds_window, TrimBound};
pub(super) use trim_fit::{notice_credit, refusal, ByteCharge, TrimFit};

use grapt_provider::ProviderRequest;
use grapt_runtime::provider_source::ContextAdmissionRefusal;
use grapt_runtime::{PlanRefusal, PlannedAttempt};
use grapt_types::ContextFailure;

use super::{PlanContext, RequestBoundary};
use crate::continuation::admission;

mod mail_fit;
pub(super) use mail_fit::MailFit;

/// Context sizing, compaction policy, and trim recovery state owned by one
/// execution plan.
#[derive(Default)]
pub(super) struct ContextAdmission {
    pub(super) accounting: crate::continuation::admission::Accounting,
    pub(super) diagnosis: crate::continuation::admission::DiagnosisSlot,
    pub(super) trim_feedback: Option<crate::application::context_trim_notice::TrimFeedback>,
    /// A failed proactive summary may defer only this step's ceiling.
    defer_ceiling: bool,
    /// The encoded estimate of this plan's request as trimmed, which every
    /// later size of the same unchanged request reads.
    trimmed: Option<u64>,
    pub(super) durable_trim_recovery: bool,
    /// How many items this request carries that compaction could remove:
    /// earlier inputs before the current one, and model outputs, replays and
    /// tool results from any turn or step. With none, it has nothing to do.
    pub(super) compactable_items: usize,
    /// What an uncalibrated count charges a unit per byte, measured on the
    /// request as it will be sent (after any trim): those items, and the
    /// agent mail appended beside them. Where the envelope crowds out a
    /// budgeted summary ([`Self::envelope_fills_window`]), the fixed part
    /// is judged on the densest bound like a request with nothing
    /// compactable. `None`, or an envelope that fits, charges the whole
    /// request a unit per byte.
    pub(super) byte_charged: Option<ByteCharge>,
    /// Whether charging instructions and tools a unit per byte would leave
    /// too little room for the budgeted summary ([`envelope_fills`]).
    pub(super) envelope_fills_window: bool,
    /// Where this request's history starts when a trimmed retry reads from
    /// the newest window the read bounds serve; what lies before is omitted.
    pub(super) window_floor: Option<grapt_types::EventSeq>,
    /// The newest reasoning this plan's history left out for the replay
    /// bound. Its session compacts for that alone, so the next epoch starts
    /// with the whole allowance, instead of the model losing its latest
    /// thinking on every request from here on.
    pub(super) reasoning_omitted:
        Option<grapt_engine::continuation::request_context::ReasoningOmission>,
    /// The Session's `compaction` config: threshold on/off and headroom.
    pub(super) compaction: grapt_extensions::compaction_config::CompactionSettings,
    /// The smallest encoded body the serving target refused for its size,
    /// which a gateway can hold below the model window.
    pub(super) body_limit: Option<u64>,
    /// A size failure before a restart owes this input a trimmed retry, and
    /// nothing in memory names the bound it broke: the window, or a smaller
    /// body limit no longer observed. Fitting the window proves nothing.
    pub(super) unmeasured_size_recovery: bool,
    /// The serving target, encoded body and transport outcome of the last
    /// admitted request, kept only while an answer from that target bounds
    /// its body. The outcome is the one its transport records into, which
    /// outlives the next plan's reset of the diagnosis.
    pub(super) sent_body: Option<(
        crate::continuation::compaction_recovery::BodyTarget,
        Option<u64>,
        grapt_runtime::SendOutcome,
    )>,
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

    pub(super) fn begin_plan(&mut self, step: grapt_types::StepNumber) {
        self.defer_ceiling = self.diagnosis.policy_deferred(step);
        self.reasoning_omitted = None;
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
        if self.trim_request(request, boundary, trim_requested, budget, encoding)? {
            // The estimate counts the body, then its images' tokens.
            let images = admission::images(admission::input(request));
            if let Some(bytes) = self.trimmed.and_then(|size| size.checked_sub(images)) {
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
            self.diagnosis
                .record_unknown_notices(std::mem::take(&mut boundary.unknown_notices));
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
        self.diagnosis
            .record_unknown_notices(std::mem::take(&mut boundary.unknown_notices));
        Ok(context)
    }

    pub(super) fn admit(
        &mut self,
        context: &PlanContext,
        planned: &PlannedAttempt,
        budget: Option<u64>,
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
        self.admit_at(planned, durable, budget)
    }

    /// The last admitted request was answered: its transport saw a terminal
    /// answer, whether or not the provider reported usage, or the provider
    /// confirmed `confirmed` usage for it. A body limit its target held at or
    /// below that request's size no longer describes the target; a smaller
    /// body is one the limit admits, which moves the trim target up. A model
    /// that never reports usage learns its limit as fast as one that does.
    pub(super) fn accept_sent_body(
        &mut self,
        context: &PlanContext,
        confirmed: Option<admission::ConfirmedUsage>,
    ) {
        let (Some((target, bytes, outcome)), PlanContext::Durable(continuation)) =
            (self.sent_body.take(), context)
        else {
            return;
        };
        let Some(bytes) = outcome.wire_bytes().or(bytes) else {
            return;
        };
        let usage = confirmed.is_some_and(|usage| usage.input.is_some() || usage.context.is_some());
        if usage || outcome.answered() {
            continuation.body_accepted(&target, bytes);
        }
    }

    fn admit_at(
        &mut self,
        planned: &PlannedAttempt,
        durable: DurableAdmission,
        budget: Option<u64>,
    ) -> Result<Option<grapt_types::CompactionTrigger>, ContextAdmissionRefusal> {
        use crate::continuation::admission;
        let budget = budget.ok_or(ContextFailure::CompactionFailed)?;
        // A count too small to be the request it reports sizes nothing here:
        // neither the next request, the ceiling nor a compaction's own call.
        let confirmed = durable
            .confirmed
            .map_err(ContextAdmissionRefusal::confirmed_usage_unavailable)?
            .map(|usage| self.accounting.credible_usage(usage));
        // A compacted/rebuilt context no longer contains the old request;
        // its pre-compaction usage must not trigger another compaction.
        let context_usage = confirmed
            .filter(|_| self.trimmed.is_none())
            .filter(|_| self.accounting.previous_context_is_retained(planned))
            .and_then(|usage| usage.context);
        let mut estimate = self.accounting.estimate(
            &planned.request,
            planned.authority.model(),
            confirmed.and_then(|usage| usage.input),
        )?;
        if let Some(tokens) = self.trimmed {
            estimate.tokens = tokens;
            estimate.basis = admission::EstimateBasis::Estimated;
        }
        // Both the ceiling and the window judge this one size.
        let judged = self.judged_request(&planned.request, estimate, self.byte_charged, false)?;
        self.accounting.record_context(planned.context.as_ref());
        self.diagnosis
            .record_calibration(self.accounting.calibration_for(planned.authority.model()));
        self.diagnosis
            .record_tokens(estimate.tokens, confirmed.and_then(|usage| usage.input));
        // Last admission gate before dispatch: report the request's byte
        // shape without touching the request itself, and only when a
        // debug subscriber is enabled.
        if tracing::enabled!(tracing::Level::DEBUG) {
            let breakdown = wire_byte_breakdown(&planned.request);
            tracing::debug!(
                system_bytes = breakdown.system_bytes,
                tools_bytes = breakdown.tools_bytes,
                history_bytes = breakdown.history_bytes,
                tool_results_bytes = breakdown.tool_results_bytes,
                estimated_payload_bytes = breakdown.estimated_payload_bytes,
                "provider request wire byte breakdown"
            );
        }
        let trigger = grapt_types::CompactionTrigger::PolicyThreshold;
        self.diagnosis.record(admission::AdmissionDiagnosis {
            trigger,
            estimate_basis: estimate.basis,
            // The number the threshold was judged on.
            estimate: judged,
            budget,
            confirmed: self.accounting.confirmed_input(planned.authority.model()),
            reasoning_omitted: self.reasoning_omitted,
        });
        let reserve = admission::output_reserve(&planned.request, budget);
        let decided = self.decide(judged, context_usage, durable.compactable, reserve, budget);
        self.report_reasoning_omission(&decided);
        decided
    }

    /// Whether a request `judged` at that size compacts, is sent, or is
    /// refused because nothing in it could be compacted.
    fn decide(
        &self,
        judged: u64,
        context_usage: Option<u64>,
        compactable: Result<bool, ContextFailure>,
        reserve: u32,
        budget: u64,
    ) -> Result<Option<grapt_types::CompactionTrigger>, ContextAdmissionRefusal> {
        let trigger = grapt_types::CompactionTrigger::PolicyThreshold;
        if self.compactable_items == 0 && !admission::fits(judged, reserve, budget) {
            return Err(ContextFailure::ContextUnfittable.into());
        }
        // Recheck the actual window even on a deferred step. A hook or new
        // mail may have changed the request during the summary call.
        //
        // When the previous request's context is retained but its provider
        // reported no usage, judge the ceiling on this request's local estimate:
        // otherwise a provider that omits usage leaves 90% of the window
        // unreachable and the Session runs until the provider overflows.
        if !self.defer_ceiling && self.ceiling_reached(judged, context_usage, budget) {
            return Ok(Some(trigger));
        }
        // Compacting again with nothing new since the last compaction would
        // only re-summarize its summary, and so would compacting history whose
        // every call repeats what the last compaction summarized (the reread
        // loop of CONTEXT-QUALITY-01 J04). The threshold then only decides
        // when to compact, as the oracle's is: the request goes out while it
        // fits the model's window, and only a request that does not still
        // asks to compact, which then fails as no progress.
        if !compactable? {
            return Ok((!admission::fits(judged, reserve, budget)).then_some(trigger));
        }
        // The replay bound keeps the oldest reasoning, so the prefix stays
        // the one the provider cached; only a new epoch makes room for more.
        if self.reasoning_omitted.is_some()
            && self.compaction.auto
            && !self.defer_ceiling
            && self.trimmed.is_none()
            && self.compactable_items > 0
        {
            return Ok(Some(trigger));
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

    /// Say that this request could not carry its newest reasoning, and whether
    /// it compacts for it, goes out without it or was refused. A refused one
    /// never ran without its reasoning, so it is not counted.
    fn report_reasoning_omission(
        &self,
        decided: &Result<Option<grapt_types::CompactionTrigger>, ContextAdmissionRefusal>,
    ) {
        let Some(omitted) = self.reasoning_omitted else {
            return;
        };
        let outcome = match decided {
            Ok(Some(_)) => "compacting",
            Ok(None) => "sending without it",
            Err(_) => "refused",
        };
        let count = (decided.is_ok()).then(|| self.accounting.count_reasoning_omission());
        let session = self.accounting.session().map_or("none", |id| id.as_str());
        tracing::warn!(
            session,
            items = omitted.items,
            bytes = omitted.bytes,
            count,
            outcome,
            "reasoning replay saturated"
        );
        crate::diagnostics::report(format!(
            "session {session}: reasoning_replay_saturated={omitted}{}; {outcome}",
            count.map_or_else(String::new, |count| format!(" count={count}"))
        ));
    }

    /// Compaction cannot shrink a request with nothing compactable, so
    /// refusing it is final. Until this target reports its own usage, a byte
    /// bound, or another target's ratio, only proves it too large when even
    /// the densest tokenizer could not fit it; otherwise the provider's own
    /// count decides, and its usage calibrates the next one. `densest` gives
    /// that bound for an estimated or provisional count, less the `charged`
    /// units and image tokens counted apart.
    ///
    /// Where instructions and tools leave too little room for the budgeted summary at
    /// a unit per byte, the same holds for the part no compaction removes,
    /// including instructions, tools and current input. Uncalibrated, only
    /// `charged`, what compaction could remove and the agent mail Grapt chose
    /// to pack beside it, is then charged a unit per byte. Charging the rest
    /// so too gave a 32K-window model that reports no usage a first request
    /// on the densest bound and every later one, however small its history, a
    /// count past the window that no compaction could lower. Elsewhere
    /// `charged` is set aside and a unit per byte bounds the whole request, as
    /// it bounds the summary and the request a compaction rebuilds: an input
    /// that fits only on the densest bound is one no summary makes room for,
    /// and it fails here rather than after one. Agent mail, content Grapt
    /// chooses to pack, is sized against the whole request a unit per byte
    /// where that leaves room, else as admission charges it
    /// ([`MailFit::by_admission`]), never past what admission sends; and
    /// with nothing compactable, agent mail alone is charged a unit per byte
    /// beside the rest on the densest bound, so a first request cannot pack
    /// past the window. `packing` charges the whole request a unit per byte.
    pub(super) fn judged_size(
        &self,
        estimate: admission::Estimate,
        charged: Option<ByteCharge>,
        packing: bool,
        densest: impl FnOnce(&admission::Estimate, ByteCharge) -> Result<u64, ContextFailure>,
    ) -> Result<u64, ContextFailure> {
        use crate::continuation::admission::EstimateBasis;
        let beside = |charged: ByteCharge| {
            let units = match estimate.basis {
                EstimateBasis::Estimated => charged.units.min(estimate.tokens),
                _ => charged.units,
            };
            densest(&estimate, ByteCharge { units, ..charged })?
                .checked_add(units)
                .ok_or(ContextFailure::CompactionFailed)
        };
        if self.compactable_items == 0 {
            let judged = match estimate.basis {
                EstimateBasis::Estimated | EstimateBasis::Provisional => {
                    beside(charged.unwrap_or_default())?
                }
                EstimateBasis::ConfirmedPrefix
                | EstimateBasis::Calibrated
                | EstimateBasis::StructuralWindow => estimate.tokens,
            };
            // Packing a first request keeps its margin, but never charges
            // less than admission will: a provisional count scaled from
            // another target's ratio charges mail below its bytes.
            return Ok(if packing {
                judged.max(estimate.tokens)
            } else {
                judged
            });
        }
        let charged = charged.filter(|_| self.envelope_fills_window && !packing);
        match (estimate.basis, charged) {
            (EstimateBasis::Estimated, Some(charged)) => beside(charged),
            _ => Ok(estimate.tokens),
        }
    }

    /// The size admission judges `request` at from `estimate`: [`Self::judged_size`]
    /// with `charged` counted apart from the densest bound of the rest.
    fn judged_request(
        &self,
        request: &ProviderRequest,
        estimate: admission::Estimate,
        charged: Option<ByteCharge>,
        packing: bool,
    ) -> Result<u64, ContextFailure> {
        self.judged_size(estimate, charged, packing, |estimate, charged| {
            let units = match estimate.basis {
                admission::EstimateBasis::Provisional => admission::estimate(request)?,
                _ => estimate.tokens,
            };
            Ok(admission::densest_beside(
                request,
                units.saturating_sub(charged.units),
                charged.images,
            ))
        })
    }

    /// The count admission judges `request` as trimmed by, where it sends
    /// it: judged on `tokens`, its encoded estimate, with what it charges a
    /// unit per byte measured on it, within the window and below the
    /// universal ceiling, as [`Self::admit`] will judge it.
    pub(super) fn admits_trimmed(
        &self,
        request: &ProviderRequest,
        budget: u64,
        tokens: u64,
    ) -> Option<u64> {
        let basis = admission::EstimateBasis::Estimated;
        let estimate = admission::Estimate { tokens, basis };
        let reserve = admission::output_reserve(request, budget);
        self.judged_request(request, estimate, self.byte_charged, false)
            .ok()
            .filter(|judged| {
                !self.ceiling_reached(*judged, None, budget)
                    && admission::fits(*judged, reserve, budget)
            })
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
}

/// What context admission reads from the Session's durable history.
struct DurableAdmission {
    confirmed: Result<Option<admission::ConfirmedUsage>, admission::ConfirmedUsageError>,
    /// Whether anything new since the last compaction could be compacted;
    /// its read failure counts only where admission asks.
    compactable: Result<bool, ContextFailure>,
}

fn compactable_at(
    continuation: &crate::continuation::ContinuationRead<'_, '_>,
) -> Result<bool, ContextFailure> {
    Ok(continuation
        .compactable_since_compaction()
        .map_err(|_| ContextFailure::CompactionFailed)?
        && continuation
            .repeated_since_compaction()
            .map_err(|_| ContextFailure::CompactionFailed)?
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
        self.trimmed = None;
        if !trim_requested {
            return Ok(false);
        }
        drop_unsendable(request, boundary);
        self.charge_history(request, boundary, budget);
        let budget = budget.ok_or_else(|| refusal("context trim has no model budget".into()))?;
        let bound = self
            .trim_limit(request, boundary.history_start, budget, &encoding)
            .map_err(|error| refusal(error.to_string()))?;
        let (limit, reserve) = (bound.limit, bound.reserve);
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
        let (after, credit) = if before > limit {
            // A body the serving target refused bounds this request only from
            // above: the next one it accepts is any smaller one, so what the
            // projection reaches is kept wherever it shrank the request.
            let mail_tail = boundary.mail.len()
                + usize::from(matches!(
                    admission::input(request).last(),
                    Some(grapt_provider::CodexInputItem::EffortUpdate(_))
                ));
            let bounds = (boundary.history_start, boundary.protected_from, mail_tail);
            let project = if self.unmeasured_size_recovery || bound.body_binding {
                crate::context_projection::shrink
            } else {
                crate::context_projection::trim_beside
            };
            let original = request.clone();
            let trimmed = project(
                request,
                bounds,
                &boundary.provenance,
                crate::history_notices::CONTEXT_TRIM_LABEL,
                &encoding,
                limit,
            )
            .map_err(|error| refusal(error.to_string()))?;
            // What no trim can shrink (history the last compaction kept
            // verbatim beside its summary) goes to admission untrimmed, so
            // compaction runs again instead of this input being refused, and
            // every input after it, for as long as the Session lives.
            // Single-turn requests (`compactable_items == 0`) also defer to
            // `admit_at` so calibrated / densest sizing judges them against the
            // real window rather than the raw-byte 90% trim limit. Only when
            // `compactable_items > 0` and even the protected-minimum `floor`
            // fails `admission::fits` against the real window do we refuse as
            // `ContextUnfittable`.
            let Some(trimmed) = trimmed else {
                if self.compactable_items > 0
                    && !bound.body_binding
                    && !self.unmeasured_size_recovery
                    && floor_exceeds_window(request, boundary, budget, &encoding)
                {
                    return Err(PlanRefusal::context_unfittable(format!(
                        "protected minimum exceeds {budget}-token window"
                    )));
                }
                return Ok(false);
            };
            // History the projection discarded is no longer charged: only
            // what follows its label up to the protected tail, where the
            // projection left them.
            let mut projected = boundary.clone();
            (projected.history_start, projected.protected_from) = trimmed.history;
            self.charge_history(request, &projected, Some(budget));
            // Admission judges what trim sends by the same charge: a
            // projection it would refuse is no trim, and the request goes to
            // admission as it was, as one no trim can shrink does.
            let Some(judged) = self.admits_trimmed(request, budget, trimmed.after) else {
                *request = original;
                self.charge_history(request, boundary, Some(budget));
                return Ok(false);
            };
            let credit = notice_credit(trimmed.after, judged, bound.envelope_credit);
            (trimmed.after, credit)
        } else {
            (before, bound.envelope_credit)
        };
        // The notice states the capacity the trim measured against, in its
        // own encoded bytes: the window, with the credit admission gave below.
        let estimate = grapt_session::notice::ContextEstimate {
            before,
            after,
            output_reserve: reserve,
            budget: budget.saturating_add(credit),
        };
        if let Some(feedback) = &self.trim_feedback {
            feedback
                .record(estimate, window_floor)
                .map_err(|error| refusal(error.to_string()))?;
            self.trim_feedback = None;
        }
        self.trimmed = Some(after);
        Ok(true)
    }

    /// Measure what `request` charges a unit per byte as it will be sent
    /// in a `budget`-token window.
    pub(super) fn charge_history(
        &mut self,
        request: &ProviderRequest,
        boundary: &RequestBoundary,
        budget: Option<u64>,
    ) {
        let input = admission::input(request);
        self.compactable_items = boundary.compactable(input);
        self.byte_charged = boundary.byte_charge(input);
        self.envelope_fills_window = envelope_fills(request, boundary.history_start, budget);
    }

    /// The estimate a trimmed request must come within, beside its output
    /// reserve, below the universal ceiling, any configured compaction limit
    /// and any body limit the serving target enforced; and that reserve.
    ///
    /// The window bounds are counted in encoded bytes, a byte per token.
    /// Where the instructions and tools before `history_start` crowd out a
    /// budgeted summary ([`envelope_fills`]), credit them down to the densest
    /// bound as admission does on the first request. Admission then judges
    /// the projection itself ([`Self::admits_trimmed`]).
    fn trim_limit(
        &self,
        request: &ProviderRequest,
        history_start: usize,
        budget: u64,
        encoding: &grapt_provider::RequestEncoding,
    ) -> Result<TrimBound, grapt_provider::RequestEncodingError> {
        let reserve = u64::from(admission::output_reserve(request, budget));
        let window = budget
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
        let envelope_credit = if envelope_fills(request, history_start, Some(budget)) {
            let mut envelope = request.clone();
            admission::input_mut(&mut envelope).truncate(history_start);
            let bytes = encoding.estimate(&envelope)?;
            bytes.saturating_sub(admission::densest(&envelope, bytes))
        } else {
            0
        };
        let window = window.saturating_add(envelope_credit);
        // The estimate counts encoded bytes, so it bounds the body too.
        let body = self.body_limit.unwrap_or(u64::MAX).saturating_sub(1);
        Ok(TrimBound {
            limit: window.min(body),
            reserve,
            envelope_credit,
            body_binding: body < window,
        })
    }
}

pub(super) use super::wire_metrics::wire_byte_breakdown;
