//! Agent mail is a coding request's final, optional suffix, sized by the
//! count admission judges the request that carries it on.
use super::*;
use crate::continuation::admission;
use grapt_session::inbox::operation_mail::OperationMailBatch;

impl ProductPlan {
    /// Charge history, fit agent mail, re-append any held mid-turn effort
    /// update after the mail suffix, recharge admission, and finalize context.
    pub(super) fn finalize_coding_request(
        &mut self,
        step: StepNumber,
        target: &ResolvedModelTarget,
        authority: grapt_config::policy::SnapshotBuilder,
        (mut request, mut boundary): (ProviderRequest, RequestBoundary),
        context: Option<grapt_types::RequestContextIdentity>,
        trailing_effort: Option<grapt_provider::CodexInputItem>,
    ) -> Result<PreparedRequest, PlanRefusal> {
        // Mail fit_mail appends is sent beside the durable conversation until
        // its request is sent; then that conversation carries it.
        let mail = admission::input(&request).len();
        // Mail is sized beside this history; admission charges it with them.
        let budget = self.route.targets.context_tokens();
        self.admission.charge_history(&request, &boundary, budget);
        let operation_mail = self.fit_mail(
            step,
            target,
            context.as_ref(),
            &boundary,
            &mut request,
            trailing_effort.as_ref(),
        )?;
        boundary.mail = admission::input(&request)[mail..].to_vec();
        if let Some(effort) = trailing_effort {
            admission::input_mut(&mut request).push(effort);
        }
        self.admission.charge_history(&request, &boundary, budget);
        let context = self.finalize_context(&mut request, &mut boundary, context)?;
        Ok(PreparedRequest {
            operation_mail,
            authority,
            request,
            context,
        })
    }

    /// Size mail after hooks, tool selection and provider output limits,
    /// before admission or any durable capture.
    pub(super) fn fit_mail(
        &self,
        step: StepNumber,
        target: &ResolvedModelTarget,
        context: Option<&grapt_types::RequestContextIdentity>,
        boundary: &RequestBoundary,
        request: &mut ProviderRequest,
        trailing_effort: Option<&grapt_provider::CodexInputItem>,
    ) -> Result<Option<OperationMailBatch>, PlanRefusal> {
        let Some(batch) = self.operation_mail(step)? else {
            return Ok(None);
        };
        let start = admission::input(request).len();
        let batch = self.size_mail(batch, target, context, boundary, request, trailing_effort)?;
        let input = admission::input_mut(request);
        input.truncate(start);
        Self::append_mail(input, batch.contents());
        Ok(Some(batch))
    }

    /// The largest run of `batch` admission sends beside `request` as it is.
    /// When none fits, the smallest is offered anyway: admission then
    /// compacts to make room for it (or, with nothing to compact, stops the
    /// turn), so a request never goes out while mail it was woken for waits.
    /// No run is offered past the history read bound, which admission would
    /// refuse as a failed compaction; compaction is asked for instead.
    fn size_mail(
        &self,
        batch: OperationMailBatch,
        target: &ResolvedModelTarget,
        context: Option<&grapt_types::RequestContextIdentity>,
        boundary: &RequestBoundary,
        request: &mut ProviderRequest,
        trailing_effort: Option<&grapt_provider::CodexInputItem>,
    ) -> Result<OperationMailBatch, PlanRefusal> {
        // Without a window admission refuses the request either way.
        let Some(budget) = self.route.targets.context_tokens() else {
            return Ok(batch);
        };
        let start = admission::input(request).len();
        // Only a recipient offered read_history is told to read the rest.
        let read_history = request
            .tools()
            .iter()
            .any(|tool| tool.name == grapt_extensions::tool_names::READ_HISTORY_TOOL);
        let (offered, fitted) = if self.trim_requested() {
            // A trim recovery drops older history to make room, sizing by
            // encoding; mail in the tail it protects fits what that leaves.
            let encoding = self.request_encoding();
            let Some(fit) = self
                .admission
                .trim_fit(request, boundary, budget, encoding)
                .map(|fit| fit.with_trailing(trailing_effort.cloned()))
            else {
                return Ok(batch);
            };
            fit_within(batch, read_history, |contents| fit.admits(contents))?
        } else {
            let confirmed = self.previous_confirmed_usage()?;
            let sized_base = trailing_effort.map(|effort| {
                let mut base = request.clone();
                admission::input_mut(&mut base).push(effort.clone());
                base
            });
            let Ok(Some(fit)) = self
                .admission
                .mail_fit(
                    sized_base.as_ref().unwrap_or(request),
                    target,
                    context,
                    confirmed,
                    budget,
                )
                .map(|fit| fit.map(|fit| fit.with_trailing(trailing_effort.cloned())))
            else {
                return Ok(batch);
            };
            fit_with_mail_fit(batch, read_history, &fit, request, start)?
        };
        if !fitted && exceeds_read_bound(request, start, offered.contents(), trailing_effort) {
            // Admission would refuse this as a failed read; compacting the
            // history is what makes room under the bound.
            self.admission.diagnosis.reuse_previous_request();
            return Err(PlanRefusal::new(
                "agent mail exceeds the history read bound".to_owned(),
                Some(grapt_types::CompactionTrigger::StructuralBound),
            ));
        }
        Ok(offered)
    }

    /// The provider's confirmed usage for the previous admitted request,
    /// read as admission reads it; unreadable usage is admission's to refuse.
    pub(in crate::production) fn previous_confirmed_usage(
        &self,
    ) -> Result<Option<admission::ConfirmedUsage>, PlanRefusal> {
        let (PlanContext::Durable(continuation), Some(attempt)) = (
            &self.context,
            self.admission.accounting.previous_attempt().cloned(),
        ) else {
            return Ok(None);
        };
        continuation.read_for_plan(move |reader| Ok(reader.confirmed_usage(&attempt).ok()))
    }
}

/// `batch` whole when `fits` takes it, else the largest shorter run or
/// excerpt `fits` takes, else its smallest form, unfitted. When even the
/// smallest excerpt does not fit, a minimal retrieval reference (ids and
/// total bytes only) is tried instead: where `read_history` is available
/// and the reference fits, the turn sends that and the recipient fetches
/// chunks, instead of failing on mail nothing left to compact can answer.
pub(in crate::production) fn fit_within(
    batch: OperationMailBatch,
    read_history: bool,
    mut fits: impl FnMut(&[String]) -> bool,
) -> Result<(OperationMailBatch, bool), PlanRefusal> {
    if fits(batch.contents()) {
        return Ok((batch, true));
    }
    // Shrink first: the reference is built from the retained singleton's
    // canonical source, never from a hand-built string over the batch.
    let (shrunk, fitted) = batch
        .shrink_to_fit(read_history, &mut fits)
        .map_err(PlanRefusal::from_source)?;
    if fitted {
        return Ok((shrunk, true));
    }
    if read_history {
        if let Ok(reference) = shrunk.clone().to_reference(true) {
            if fits(reference.contents()) {
                return Ok((reference, true));
            }
        }
    }
    Ok((shrunk, fitted))
}

/// Whether `request` with `contents` (and optional trailing effort) appended at
/// `start` carries more than the history reader bounds. `request` is left as it was.
fn exceeds_read_bound(
    request: &mut ProviderRequest,
    start: usize,
    contents: &[String],
    trailing_effort: Option<&grapt_provider::CodexInputItem>,
) -> bool {
    let input = admission::input_mut(request);
    input.truncate(start);
    ProductPlan::append_mail(input, contents);
    if let Some(effort) = trailing_effort {
        input.push(effort.clone());
    }
    let exceeds = admission::exceeds_read_bound(request);
    admission::input_mut(request).truncate(start);
    exceeds
}

pub(in crate::production) fn fit_with_mail_fit(
    batch: OperationMailBatch,
    read_history: bool,
    fit: &crate::production::context_trim::MailFit<'_>,
    request: &mut ProviderRequest,
    start: usize,
) -> Result<(OperationMailBatch, bool), PlanRefusal> {
    if fit.admits(&[]) {
        return fit_within(batch, read_history, |contents| {
            fit.admits_sent(request, start, contents)
        });
    }
    if fit.may_repeat_prior(batch.contents()) {
        let candidate = fit_within(batch.clone(), read_history, |contents| {
            fit.admits_sent(request, start, contents)
        })?;
        if candidate.1 {
            return Ok(candidate);
        }
    }
    let admitted = fit.by_admission();
    if admitted.admits(&[]) {
        return fit_within(batch, read_history, |contents| {
            admitted.admits_sent(request, start, contents)
        });
    }
    // Admission compacts this request whatever mail it carries;
    // only mail past the read bound would fail it instead.
    fit_within(batch, read_history, |contents| {
        !fit.exceeds_read_bound(contents)
    })
}
