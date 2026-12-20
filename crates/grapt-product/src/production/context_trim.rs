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
    /// What an uncalibrated count charges a unit per byte, measured on the
    /// request as it will be sent (after any trim): those items, and the
    /// agent mail appended beside them. Where the envelope fills the window
    /// alone ([`Self::envelope_fills_window`]) the rest, which no compaction
    /// removes, is judged on the densest bound like a request with nothing
    /// compactable. `None`, or an envelope that fits, charges the whole
    /// request a unit per byte.
    pub(super) byte_charged: Option<ByteCharge>,
    /// Whether this request's instructions and tools alone fill its window
    /// a unit per byte ([`envelope_fills`]).
    pub(super) envelope_fills_window: bool,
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
    /// that bound for an estimated or provisional count, less the `charged`
    /// units and image tokens counted apart.
    ///
    /// Where the instructions and tools alone fill the window a unit per
    /// byte, the same holds for the part of a request no compaction removes:
    /// its instructions, tools and current input. Uncalibrated, only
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
        densest: impl FnOnce(
            &admission::Estimate,
            ByteCharge,
        ) -> Result<u64, grapt_types::ContextFailure>,
    ) -> Result<u64, grapt_types::ContextFailure> {
        use crate::continuation::admission::EstimateBasis;
        let beside = |charged: ByteCharge| {
            let units = match estimate.basis {
                EstimateBasis::Estimated => charged.units.min(estimate.tokens),
                _ => charged.units,
            };
            densest(&estimate, ByteCharge { units, ..charged })?
                .checked_add(units)
                .ok_or(grapt_types::ContextFailure::CompactionFailed)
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
    ) -> Result<u64, grapt_types::ContextFailure> {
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
    /// it: judged on its encoding, with what it charges a unit per byte
    /// measured on it, within the window and below the universal ceiling,
    /// as [`Self::admit`] will judge it.
    pub(super) fn admits_trimmed(
        &self,
        request: &ProviderRequest,
        budget: u64,
        encoding: &grapt_provider::RequestEncoding,
    ) -> Option<u64> {
        let tokens = encoding.estimate(request).ok()?;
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
            packing: true,
        }))
    }
}

/// One planned request, measured once, against which each candidate run of
/// agent mail is judged as admission will judge the request that carries it.
#[derive(Clone)]
pub(super) struct MailFit<'a> {
    admission: &'a ContextAdmission,
    sizing: admission::SuffixSizing,
    target: &'a grapt_types::ResolvedModelTarget,
    context: Option<&'a grapt_types::RequestContextIdentity>,
    items: usize,
    confirmed: Option<admission::ConfirmedUsage>,
    reserve: u32,
    budget: u64,
    /// Mail is content Grapt chooses to pack, so an uncalibrated count
    /// charges the whole request carrying it a unit per byte, as a margin
    /// bounds calibrated packing. Otherwise it is admission's own charge.
    packing: bool,
}

impl<'a> MailFit<'a> {
    /// This fit by admission's own charge: the history and the mail a unit
    /// per byte, the rest on the densest bound. Where an envelope alone
    /// reaches the packing bound, as a small window's can, mail is sized so
    /// rather than by the read bound alone: no run admission refuses is sent.
    pub(super) fn by_admission(&self) -> MailFit<'a> {
        MailFit {
            packing: false,
            ..self.clone()
        }
    }

    /// Whether admission sends the request with `messages` appended as it
    /// is: within the history read bound, below the universal ceiling, and
    /// within the window beside the output reserve and headroom.
    pub(super) fn admits(&self, messages: &[String]) -> bool {
        let mail = messages
            .iter()
            .try_fold(ByteCharge::default(), |charge, message| {
                Some(ByteCharge {
                    units: charge
                        .units
                        .checked_add(admission::message_charge(message).ok()?)?,
                    images: charge.images,
                })
            });
        let Ok((estimate, _)) = self.sizing.with_messages(messages) else {
            return false;
        };
        let judged = (self.admission).judged_size(
            estimate,
            self.charged(mail),
            self.packing,
            |estimate, charged| {
                Ok(self.sizing.densest_beside(
                    estimate.tokens.saturating_sub(charged.units),
                    charged.images,
                ))
            },
        );
        self.within(judged, self.items + messages.len())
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
                let items = admission::input(request);
                let mail = ByteCharge::of(items.get(self.items..).unwrap_or_default());
                let charged = self.charged(mail);
                let judged =
                    (self.admission).judged_request(request, estimate, charged, self.packing);
                self.within(judged, items.len())
            })
    }

    /// `mail`, the charge of the agent mail appended, is charged a unit per
    /// byte beside the history admission charges so, as admission charges
    /// the request that carries it; when packing, the whole request is.
    fn charged(&self, mail: Option<ByteCharge>) -> Option<ByteCharge> {
        (self.admission.byte_charged)
            .zip(mail)
            .and_then(|(history, mail)| history.plus(mail))
    }

    /// Whether a request of `items` items `judged` at that size is sent:
    /// below the universal ceiling and within the window.
    fn within(&self, judged: Result<u64, grapt_types::ContextFailure>, items: usize) -> bool {
        let Ok(judged) = judged else {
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
            let bounds = (
                boundary.history_start,
                boundary.protected_from,
                boundary.mail.len(),
            );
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
            let Some(trimmed) = trimmed else {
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
            let Some(judged) = self.admits_trimmed(request, budget, &encoding) else {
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
        self.trimmed_request = true;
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
    /// Where the instructions and tools before `history_start` alone fill
    /// the window, by the one test admission applies ([`envelope_fills`]),
    /// that bound cannot be the provider's: their first request went out on
    /// the densest bound, as admission still judges them. They are then
    /// credited down to that bound, as admission credits them, so a trimmed
    /// retry of a small-window Session is judged as its first request was;
    /// admission then judges the projection itself ([`Self::admits_trimmed`]).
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
        let limit = self
            .trim_limit(&base, boundary.history_start, budget, &encoding)
            .ok()?
            .limit;
        let floor = crate::context_projection::floor(
            &base,
            boundary.history_start,
            boundary.protected_from,
            &boundary.provenance,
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

/// The credit a trim notice records below its window for a request that
/// encodes to `after` and that admission judged at `judged`: all admission
/// credited it, the envelope and the current input on the densest bound
/// among it, and never less than the envelope's own. A retry admission
/// sends within the window then always comes within the notice's budget.
pub(super) fn notice_credit(after: u64, judged: u64, envelope_credit: u64) -> u64 {
    envelope_credit.max(after.saturating_sub(judged))
}

/// Whether what precedes `history_start` in `request`, its instructions
/// and tools among it, alone fills `budget` beside the output reserve a unit
/// per byte, as a small window's can. Only then did the Session's first
/// request go out on the densest bound alone, so only then is the part of a
/// later one no compaction removes judged there too. The rebuilt request a
/// summary leaves credits the same envelope by the same test.
fn envelope_fills(request: &ProviderRequest, history_start: usize, budget: Option<u64>) -> bool {
    let (Some(budget), Some(rest)) = (budget, admission::input(request).get(history_start..))
    else {
        return false;
    };
    let envelope = admission::estimate(request)
        .ok()
        .zip(admission::units(rest).ok())
        .map(|(whole, rest)| whole.saturating_sub(rest));
    envelope.is_some_and(|units| {
        !admission::fits(units, admission::output_reserve(request, budget), budget)
    })
}

/// Local units and the image tokens within them, charged a unit per byte
/// apart from the densest bound ([`ContextAdmission::byte_charged`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ByteCharge {
    pub(super) units: u64,
    pub(super) images: u64,
}

impl ByteCharge {
    /// What `items` charge; `None` past what a count can hold.
    pub(super) fn of<'a>(
        items: impl IntoIterator<Item = &'a grapt_provider::CodexInputItem>,
    ) -> Option<Self> {
        items.into_iter().try_fold(Self::default(), |charge, item| {
            let item = std::slice::from_ref(item);
            charge.plus(Self {
                units: admission::units(item).ok()?,
                images: admission::images(item),
            })
        })
    }

    fn plus(self, other: Self) -> Option<Self> {
        Some(Self {
            units: self.units.checked_add(other.units)?,
            images: self.images.saturating_add(other.images),
        })
    }
}

/// What a trimmed request must come within, and why.
struct TrimBound {
    limit: u64,
    reserve: u64,
    /// Encoded bytes of instructions and tools the window bound credits.
    envelope_credit: u64,
    /// Whether a refused body, not the window, sets `limit`.
    body_binding: bool,
}

/// Encoded sizing sees what send carries: replays this protocol can never
/// send (a switched target's thinking) go here exactly as there, and the
/// boundary indexes follow the items they named.
fn drop_unsendable(request: &mut ProviderRequest, boundary: &mut RequestBoundary) {
    let removed = grapt_provider::drop_foreign_replays(request);
    let shift = |index: usize| index - removed.partition_point(|at| *at < index);
    boundary.history_start = shift(boundary.history_start);
    boundary.protected_from = shift(boundary.protected_from);
    boundary.provenance = (boundary.provenance)
        .moved(|index| removed.binary_search(&index).is_err().then(|| shift(index)));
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
        let fits = crate::context_projection::trim_beside(
            &mut request,
            (
                self.boundary.history_start,
                self.boundary.protected_from,
                messages.len(),
            ),
            &self.boundary.provenance,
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

pub(super) use super::wire_metrics::wire_byte_breakdown;
