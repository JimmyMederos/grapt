//! Agent-mail admission and trim-recovery sizing helpers for `ContextAdmission`.
use super::*;
use crate::production::ProductPlan;

impl ContextAdmission {
    /// Size optional agent mail against `request` by the count admission will
    /// judge it on: this target's confirmed prefix or calibration, not raw
    /// bytes, which read several times the tokens a provider charges. `None`
    /// while a trim recovery sizes requests by their encoding instead.
    pub(in crate::production) fn mail_fit<'a>(
        &'a self,
        request: &ProviderRequest,
        target: &'a grapt_types::ResolvedModelTarget,
        context: Option<&'a grapt_types::RequestContextIdentity>,
        confirmed: Option<admission::ConfirmedUsage>,
        budget: u64,
    ) -> Result<Option<MailFit<'a>>, grapt_types::ContextFailure> {
        // The counts final admission reads, and no others.
        let confirmed = confirmed.map(|usage| self.accounting.credible_usage(usage));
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
            trailing: None,
        }))
    }

    /// Size optional agent mail during trim recovery as [`Self::trim_request`]
    /// will size the request that carries it. `None` when that request has
    /// no projection, which trimming it then refuses in its own words.
    pub(in crate::production) fn trim_fit(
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
            trailing: None,
        })
    }
}

/// One planned request, measured once, against which each candidate run of
/// agent mail is judged as admission will judge the request that carries it.
#[derive(Clone)]
pub(in crate::production) struct MailFit<'a> {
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
    /// Optional trailing mid-turn effort control re-appended after mail.
    trailing: Option<grapt_provider::CodexInputItem>,
}

impl<'a> MailFit<'a> {
    pub(in crate::production) fn with_trailing(
        mut self,
        trailing: Option<grapt_provider::CodexInputItem>,
    ) -> Self {
        self.trailing = trailing;
        self
    }

    /// This fit by admission's own charge: the history and the mail a unit
    /// per byte, the rest on the densest bound. Where an envelope alone
    /// reaches the packing bound, as a small window's can, mail is sized so
    /// rather than by the read bound alone: no run admission refuses is sent.
    pub(in crate::production) fn by_admission(&self) -> MailFit<'a> {
        MailFit {
            packing: false,
            ..self.clone()
        }
    }

    /// Whether admission sends the request with `messages` appended as it
    /// is: within the history read bound, below the universal ceiling, and
    /// within the window beside the output reserve and headroom.
    pub(in crate::production) fn admits(&self, messages: &[String]) -> bool {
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
    pub(in crate::production) fn exceeds_read_bound(&self, messages: &[String]) -> bool {
        self.sizing.with_messages(messages).is_err()
    }

    /// Whether appending messages reaches a longer request the provider confirmed.
    pub(in crate::production) fn may_repeat_prior(&self, messages: &[String]) -> bool {
        self.sizing.may_repeat_prior(messages)
    }

    /// Whether admission sends `request` with `messages` appended at
    /// `start`, by the incremental count and then the exact count of the
    /// request as sent. A run long enough to repeat a longer request the
    /// provider confirmed goes to the exact count even when the incremental
    /// one, which leaves that confirmed prefix out, refuses it. `request`
    /// is left as it was.
    pub(in crate::production) fn admits_sent(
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
        ProductPlan::append_mail(input, messages);
        if let Some(trailing) = &self.trailing {
            input.push(trailing.clone());
        }
        let admitted = self.admits_request(request);
        admission::input_mut(request).truncate(start);
        admitted
    }

    /// The exact count for the request as it will be sent.
    pub(in crate::production) fn admits_request(&self, request: &ProviderRequest) -> bool {
        let input = self.confirmed.and_then(|usage| usage.input);
        self.admission
            .accounting
            .judge(request, self.target, input)
            .is_ok_and(|estimate| {
                let items = admission::input(request);
                let extra = usize::from(self.trailing.is_some());
                let mail_start = self.items.saturating_sub(extra);
                let mail_end = items.len().saturating_sub(extra);
                let mail = ByteCharge::of(items.get(mail_start..mail_end).unwrap_or_default());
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
