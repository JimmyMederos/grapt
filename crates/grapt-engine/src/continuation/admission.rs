//! Conservative request projection; never provider-confirmed tokenizer truth.
mod anchor;
mod diagnosis;
mod persisted;
mod request_diagnostics;
mod sizing;
mod summary;
mod usage;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use grapt_provider::{CodexInputItem, ProviderRequest};
use grapt_types::{ContextFailure, SessionId};

pub use anchor::uncalibrated_units;
pub use diagnosis::{
    AdmissionDiagnosis, DiagnosisSlot, Estimate, EstimateBasis, InputNormaliser, NextPrefix,
    PlannedCoverage, RequestSnapshot,
};
pub(super) use sizing::item_charge;
pub use sizing::{
    envelope_fits, estimate, fits, input, input_mut, message_charge, output_reserve,
    summary_output_reserve, HEADROOM, OUTPUT_RESERVE,
};
pub use usage::{
    auto_compact_reached, ceiling_size, confirmed_usage_in, ConfirmedUsage, ConfirmedUsageError,
};

use anchor::{encoded_tokens, Anchor, Prior, Units};
use sizing::context_bytes;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|_| panic!("continuation admission lock poisoned"))
}

/// The margin on a target's observed confirmed-per-estimated ratio, used only
/// to bound how much content Grapt packs into a budget it chooses to fill.
///
/// Measured on the pinned cohort corpus (`fixtures/context-quality/`): scaling
/// by the last observed ratio alone under-counted 116 of 222 coding requests,
/// by up to 1.53x, when content changed after a compaction; twice the ratio
/// under-counted none. Packing at that bound can only under-fill, which is
/// safe. Judging a request's size at it is not: it is not what the provider
/// charged, so it compacted a Session at about half its real usage.
/// [`Calibration::tokens`] is the judging count.
const CALIBRATION_MARGIN: u64 = 2;

const MAX_ESTIMATED_PER_CONFIRMED: u64 = 8;

/// The tokens a unit of text costs, in sixteenths: the least and the most any
/// request of the pinned corpus measured (0.19 to 0.36). They bound how a
/// confirmed count is divided between text and the opaque replay beside it.
const TEXT_SIXTEENTHS: (u64, u64) = (3, 6);

/// Whether `confirmed` can be the whole input of a request with `text` local
/// units of text. A report implying more than [`MAX_ESTIMATED_PER_CONFIRMED`]
/// units a token is not trusted: no byte-level tokenizer in the corpus
/// exceeded about 5.3 bytes per token, so such a count more likely omits part
/// of the input than measures it.
fn plausible(confirmed: u64, text: u64) -> bool {
    confirmed > 0
        && confirmed
            .checked_mul(MAX_ESTIMATED_PER_CONFIRMED)
            .is_none_or(|bound| bound >= text)
}

/// The fewest tokens `request`, estimated at `units` uncalibrated local
/// units, can plausibly charge: its byte units at
/// [`MAX_ESTIMATED_PER_CONFIRMED`] per token, plus its image charges, which
/// are already tokens and stay whole.
pub fn densest(request: &ProviderRequest, units: u64) -> u64 {
    densest_with(image_tokens(request), units)
}

/// [`densest`] of the part of `request` left once items charging `charged`
/// image tokens are counted apart: those images are not charged again.
pub fn densest_beside(request: &ProviderRequest, units: u64, charged: u64) -> u64 {
    densest_with(image_tokens(request).saturating_sub(charged), units)
}

fn image_tokens(request: &ProviderRequest) -> u64 {
    images(input(request))
}

/// The image tokens `items` charge, which [`units`] counts within them.
pub fn images(items: &[CodexInputItem]) -> u64 {
    items
        .iter()
        .map(|item| match item {
            CodexInputItem::ImageUser { images, .. }
            | CodexInputItem::ImageToolOutput { images, .. } => images.estimated_tokens(),
            _ => 0,
        })
        .fold(0u64, u64::saturating_add)
}

/// Whether `request` carries more content than the history reader bounds,
/// which admission refuses as a failed compaction whatever its token count.
pub fn exceeds_read_bound(request: &ProviderRequest) -> bool {
    context_bytes(request).exceeds_bound()
}

/// The local admission units `items` charge, framing and image tokens
/// included, exactly as [`estimate`] charges them inside a request.
pub fn units(items: &[CodexInputItem]) -> Result<u64, ContextFailure> {
    items.iter().try_fold(0u64, |units, item| {
        units
            .checked_add(item_charge(item)?)
            .ok_or(ContextFailure::CompactionFailed)
    })
}

fn densest_with(images: u64, units: u64) -> u64 {
    let images = images.min(units);
    (units - images)
        .div_ceil(MAX_ESTIMATED_PER_CONFIRMED)
        .saturating_add(images)
}

/// Provider-confirmed input per locally estimated unit, for one exact target.
#[derive(Debug, Clone)]
pub struct Calibration {
    target: TargetKey,
    confirmed: u64,
    estimated: u64,
    /// The part of `confirmed` that `estimated`, the measured text, cost: all
    /// of it unless opaque replay stood beside ([`Self::beside`]).
    text: u64,
    /// The opaque replay units beside `estimated` in the measured request,
    /// whose charge `confirmed` includes. `None` when a durable calibration
    /// recorded before they were counted does not say.
    opaque: Option<u64>,
    /// Measured on another target and standing in until this one's own usage
    /// arrives; never recorded as this target's calibration.
    provisional: bool,
}

impl Calibration {
    /// `None` for a count that is not [`plausible`].
    fn new(target: TargetKey, confirmed: u64, estimated: u64) -> Option<Self> {
        plausible(confirmed, estimated).then_some(Self {
            target,
            confirmed,
            estimated,
            text: confirmed,
            opaque: None,
            provisional: false,
        })
    }

    /// This calibration, measured beside `opaque` units of opaque replay. The
    /// provider reports one count for both, so the replay is taken to cost its
    /// own density, up to twice it where the text could not explain the rest,
    /// and the text keeps at least its least. Leaving the replay's cost in the
    /// text ratio would price text after a large compaction at a token a byte.
    fn beside(self, opaque: u64) -> Self {
        let (least, most) = TEXT_SIXTEENTHS;
        let text_at = |sixteenths: u64| {
            let tokens = (u128::from(self.estimated) * u128::from(sixteenths)).div_ceil(16);
            u64::try_from(tokens).map_or(self.confirmed, |tokens| tokens.min(self.confirmed))
        };
        let density = grapt_provider::opaque_tokens(opaque);
        let replay = (self.confirmed - text_at(most))
            .clamp(density, density.saturating_mul(2))
            .min(self.confirmed - text_at(least));
        Self {
            text: self.confirmed - replay,
            opaque: Some(opaque),
            ..self
        }
    }

    /// This calibration as `target` reads it: itself on its own target,
    /// otherwise provisionally.
    fn for_target(&self, target: &grapt_types::ResolvedModelTarget) -> Option<Self> {
        if self.target.matches(target) {
            return Some(self.clone());
        }
        Some(self.provisional(TargetKey::new(target)))
    }

    /// This ratio standing in for `target`, which has no usage of its own yet.
    /// Raw local units run several times the tokens, so judging a switched
    /// target by them refuses history that fits, and no request ever goes out
    /// to measure the target. It judges at the measured ratio itself, as a
    /// different tokenizer may count either way; packing keeps
    /// [`CALIBRATION_MARGIN`], and a request with nothing compactable is
    /// refused only on the densest bound.
    fn provisional(&self, target: TargetKey) -> Self {
        Self {
            target,
            provisional: true,
            ..self.clone()
        }
    }

    /// The basis an estimate scaled by this calibration carries.
    const fn basis(&self) -> EstimateBasis {
        if self.provisional {
            EstimateBasis::Provisional
        } else {
            EstimateBasis::Calibrated
        }
    }

    /// `estimated` local units at the observed ratio itself, rounded up and
    /// never more than the uncalibrated estimate. This is what admission
    /// judges: this target's own provider-charged tokens per local unit.
    #[cfg(feature = "testkit")]
    pub fn tokens(&self, estimated: u64) -> Result<u64, ContextFailure> {
        self.scaled(estimated, 1)
    }

    #[cfg(not(feature = "testkit"))]
    pub(super) fn tokens(&self, estimated: u64) -> Result<u64, ContextFailure> {
        self.scaled(estimated, 1)
    }

    /// `units` of a request, or added to one already counted: the text at its
    /// observed ratio and the replay at its own rate. Replay is never
    /// discounted for what other replay turned out to cost: a compaction item
    /// says nothing of the reasoning it replaced. Only a request repeating the
    /// measured one reads that from its confirmed count.
    fn units_tokens(&self, units: Units) -> Result<u64, ContextFailure> {
        self.tokens(units.text)?
            .checked_add(self.opaque_charge(units))
            .ok_or(ContextFailure::CompactionFailed)
    }

    /// [`Self::units_tokens`] with the text at the packing margin.
    fn units_charge(&self, units: Units) -> Result<u64, ContextFailure> {
        self.charge(units.text)?
            .checked_add(self.opaque_charge(units))
            .ok_or(ContextFailure::CompactionFailed)
    }

    /// Replay at its own density, or the higher rate it was measured at.
    fn opaque_charge(&self, units: Units) -> u64 {
        let Some(measured) = self.opaque else {
            // An unknown part of this is in the ratio already, so only what
            // it must cost at least is charged beside it.
            return units.opaque.div_ceil(MAX_ESTIMATED_PER_CONFIRMED);
        };
        let observed = (u128::from(units.opaque) * u128::from(self.confirmed - self.text))
            .checked_div(u128::from(measured))
            .and_then(|tokens| u64::try_from(tokens).ok());
        grapt_provider::opaque_tokens(units.opaque).max(observed.unwrap_or(0))
    }

    /// `estimated` local units at [`CALIBRATION_MARGIN`] times the observed
    /// ratio, rounded up and never more than the uncalibrated estimate.
    ///
    /// This bounds content Grapt packs into a budget it chooses to fill
    /// (a summary payload, a working set, a rebuilt request), and is the exact
    /// inverse of [`Self::within`]. It is never a request's admission size:
    /// that is [`Self::tokens`].
    #[cfg(feature = "testkit")]
    pub fn charge(&self, estimated: u64) -> Result<u64, ContextFailure> {
        self.scaled(estimated, CALIBRATION_MARGIN)
    }

    #[cfg(not(feature = "testkit"))]
    pub(super) fn charge(&self, estimated: u64) -> Result<u64, ContextFailure> {
        self.scaled(estimated, CALIBRATION_MARGIN)
    }

    /// The most local units whose marginal charge at [`CALIBRATION_MARGIN`]
    /// times the observed ratio stays within `tokens`, and never fewer than
    /// `tokens`, as that charge never exceeds its estimate. Used only to size
    /// content Grapt chooses to pack, never to judge a request the provider
    /// already accounted for.
    pub(super) fn within(&self, tokens: u64) -> u64 {
        let units = u128::from(tokens)
            .saturating_mul(u128::from(self.estimated))
            .checked_div(u128::from(self.text).saturating_mul(u128::from(CALIBRATION_MARGIN)))
            .unwrap_or(0);
        u64::try_from(units).unwrap_or(u64::MAX).max(tokens)
    }

    fn scaled(&self, estimated: u64, margin: u64) -> Result<u64, ContextFailure> {
        let scaled = u128::from(estimated)
            .checked_mul(u128::from(self.text))
            .and_then(|value| value.checked_mul(u128::from(margin)))
            .ok_or(ContextFailure::CompactionFailed)?
            .div_ceil(u128::from(self.estimated));
        Ok(u64::try_from(scaled).map_or(estimated, |scaled| scaled.min(estimated)))
    }
}

/// The latest calibration, admitted request and confirmed request per Session,
/// shared by its successive executions so a new prompt does not fall back to
/// the byte bound or count its whole history from scratch. The calibration
/// and the confirmed request also survive a restart (see [`persisted`]).
/// Bounded; an evicted Session only loses its accounting, never correctness.
#[derive(Clone, Default)]
pub struct SessionCalibrations(Arc<Mutex<BTreeMap<SessionId, SessionAccounting>>>);

impl std::fmt::Debug for SessionCalibrations {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SessionCalibrations")
    }
}

#[derive(Default)]
struct SessionAccounting {
    wire: request_diagnostics::WireHistory,
    calibration: Option<Calibration>,
    /// The latest request sent, answered or not.
    previous: Option<Prior>,
    /// The latest request answered with an input count.
    anchor: Option<Anchor>,
    /// How many requests this process planned without their newest reasoning.
    reasoning_omissions: u64,
    /// Whether this process already read the durable calibration.
    restored: bool,
    /// The calibration last read from or written to the Session's log.
    written: Option<grapt_session::notice::TokenCalibration>,
}

impl SessionAccounting {
    fn confirm(&mut self, anchor: Anchor) {
        self.calibration = Some(anchor.calibration.clone());
        self.anchor = Some(anchor);
    }
}

const MAX_CALIBRATED_SESSIONS: usize = 256;

impl SessionCalibrations {
    /// `session`'s calibration as `target` reads it, for a compaction that
    /// runs before the execution plans its first request.
    pub fn calibration_for(
        &self,
        session: &SessionId,
        target: &grapt_types::ResolvedModelTarget,
    ) -> Option<Calibration> {
        self.get(session).0?.for_target(target)
    }

    fn get(&self, session: &SessionId) -> (Option<Calibration>, Option<Prior>, Option<Anchor>) {
        let sessions = lock(&self.0);
        sessions.get(session).map_or((None, None, None), |held| {
            (
                held.calibration.clone(),
                held.previous.clone(),
                held.anchor.clone(),
            )
        })
    }

    fn update(&self, session: &SessionId, change: impl FnOnce(&mut SessionAccounting)) {
        let mut sessions = lock(&self.0);
        if !sessions.contains_key(session) && sessions.len() >= MAX_CALIBRATED_SESSIONS {
            let _ = sessions.pop_first();
        }
        change(sessions.entry(session.clone()).or_default());
    }
}

#[derive(Debug, Default)]
pub struct Accounting {
    /// The latest request sent, whose usage admission reads next.
    previous: Option<Prior>,
    /// The latest request answered with an input count.
    anchor: Option<Anchor>,
    pending: Option<Prior>,
    calibration: Option<Calibration>,
    session: Option<(SessionCalibrations, SessionId)>,
    recovery_encoding: Option<grapt_provider::RequestEncoding>,
}

#[derive(Debug, Clone)]
struct TargetKey {
    model: grapt_types::ModelRef,
    route: grapt_types::ModelRouteId,
    account: grapt_types::AccountId,
    credential: grapt_types::CredentialVersion,
    policy: grapt_types::PolicyVersion,
}

impl TargetKey {
    fn new(target: &grapt_types::ResolvedModelTarget) -> Self {
        Self {
            model: target.model_ref().clone(),
            route: target.route().clone(),
            account: target.account().clone(),
            credential: target.credential_version().clone(),
            policy: target.policy().clone(),
        }
    }

    fn matches(&self, target: &grapt_types::ResolvedModelTarget) -> bool {
        self.model.is_same_issuance(target.model_ref())
            && &self.route == target.route()
            && &self.account == target.account()
            && &self.credential == target.credential_version()
            && &self.policy == target.policy()
    }
}

impl Accounting {
    pub fn set_recovery_encoding(&mut self, encoding: Option<grapt_provider::RequestEncoding>) {
        self.recovery_encoding = encoding;
    }
    /// Share this Session's calibration and last admitted request with its
    /// later executions, so the first Step of a new prompt is charged from
    /// the provider's confirmed count of the history it repeats.
    pub fn for_session(sessions: SessionCalibrations, session: SessionId) -> Self {
        let (calibration, previous, anchor) = sessions.get(&session);
        Self {
            previous,
            anchor,
            calibration,
            session: Some((sessions, session)),
            ..Self::default()
        }
    }

    pub fn previous_attempt(&self) -> Option<&grapt_types::PhysicalAttemptId> {
        self.previous
            .as_ref()
            .and_then(|previous| previous.attempt.as_ref())
    }

    /// Context identity changes on compaction; catalog/schema refreshes do not.
    pub fn previous_context_is_retained(&self, planned: &grapt_runtime::PlannedAttempt) -> bool {
        self.context_retained(
            planned.authority.model(),
            planned.context.as_ref(),
            input(&planned.request).len(),
        )
    }

    /// [`Self::previous_context_is_retained`] for a request still being
    /// planned: its target, context identity and input length.
    pub fn context_retained(
        &self,
        target: &grapt_types::ResolvedModelTarget,
        context: Option<&grapt_types::RequestContextIdentity>,
        items: usize,
    ) -> bool {
        self.previous.as_ref().is_some_and(|prior| {
            prior.target.matches(target)
                && prior.context.as_ref() == context
                && items >= prior.items
        })
    }

    pub fn record_context(&mut self, context: Option<&grapt_types::RequestContextIdentity>) {
        if let Some(pending) = &mut self.pending {
            pending.context = context.cloned();
        }
    }

    /// The calibration valid for `target`: its own usage's when there is
    /// any, otherwise the last measured target's, provisionally.
    pub fn calibration_for(
        &self,
        target: &grapt_types::ResolvedModelTarget,
    ) -> Option<Calibration> {
        self.calibration.as_ref()?.for_target(target)
    }

    /// The confirmed input of the last answered request on `target`, which
    /// its estimates are read from.
    pub fn confirmed_input(&self, target: &grapt_types::ResolvedModelTarget) -> Option<u64> {
        let anchor = self.anchor_for(target, None)?;
        Some(anchor.calibration.confirmed)
    }

    /// `usage`, the previous request's, without the counts that request is
    /// too large for: they say nothing about its size.
    pub fn credible_usage(&self, usage: ConfirmedUsage) -> ConfirmedUsage {
        let Some(prior) = &self.previous else {
            return usage;
        };
        let credible = |count: &u64| plausible(*count, prior.units.text);
        ConfirmedUsage {
            input: usage.input.filter(credible),
            context: usage.context.filter(credible),
        }
    }

    pub fn session(&self) -> Option<&SessionId> {
        self.session.as_ref().map(|(_, session)| session)
    }

    /// Count one more request that compacts for its newest reasoning or goes
    /// out without it, and how many this Session has had in this process.
    pub fn count_reasoning_omission(&self) -> u64 {
        let mut count = 1;
        if let Some((sessions, session)) = &self.session {
            sessions.update(session, |shared| {
                shared.reasoning_omissions = shared.reasoning_omissions.saturating_add(1);
                count = shared.reasoning_omissions;
            });
        }
        count
    }

    /// Size later requests from `anchor`, the newest answer.
    fn confirm(&mut self, anchor: Anchor) {
        if let Some((sessions, session)) = &self.session {
            sessions.update(session, |shared| shared.confirm(anchor.clone()));
        }
        self.calibration = Some(anchor.calibration.clone());
        self.anchor = Some(anchor);
    }

    pub fn admitted(&mut self, attempt: &grapt_types::PhysicalAttemptId) {
        self.previous = self.pending.take().map(|mut prior| {
            prior.attempt = Some(attempt.clone());
            prior
        });
        if let (Some((sessions, session)), Some(previous)) = (&self.session, &self.previous) {
            sessions.update(session, |shared| shared.previous = Some(previous.clone()));
        }
    }

    pub fn estimate(
        &mut self,
        request: &ProviderRequest,
        target: &grapt_types::ResolvedModelTarget,
        confirmed: Option<u64>,
    ) -> Result<Estimate, ContextFailure> {
        self.pending = None;
        let units = Units::of(request)?;
        // The previous admitted request's confirmed input, on this exact
        // target, both calibrates later estimates and, when this request
        // repeats it exactly and only adds to it, replaces the estimate for
        // that prefix. Left unanswered, it changes neither, and the last
        // answered request stands for both. That may be one of an earlier
        // execution of this Session.
        if let Some(anchor) = self.answered(target, confirmed) {
            self.confirm(anchor);
        }
        let estimate = self.judged(request, units, target, None)?;
        // Bound the disposable copy even when provider usage discounts a
        // prefix, in the unit the history reader bounds: its content bytes.
        // Framing, identities and tool schemas count toward the estimate but
        // not the read bound, so judging them here refused, as a failed
        // compaction, a request the reader had just admitted near the bound.
        if exceeds_read_bound(request) {
            return Err(ContextFailure::CompactionFailed);
        }
        self.pending = Prior::of(request, TargetKey::new(target), units);
        Ok(estimate)
    }

    /// What [`Self::estimate`] would count for `request` followed by any user
    /// messages, without recording anything. A planner sizes optional input
    /// (agent mail) with it before admission judges the request, so both
    /// read the same calibrated or provider-confirmed count. `None` while a
    /// trim recovery sizes requests by their encoding instead.
    pub fn suffix_sizing(
        &self,
        request: &ProviderRequest,
        target: &grapt_types::ResolvedModelTarget,
        confirmed: Option<u64>,
    ) -> Result<Option<SuffixSizing>, ContextFailure> {
        if self.recovery_encoding.is_some() {
            return Ok(None);
        }
        let items = input(request).len();
        let answered = self.answered(target, confirmed);
        // A suffix never changes a prefix the base request already contains;
        // a longer prior request is matched against the whole one instead,
        // which a run of mail can grow the base into.
        let prior = self
            .anchor_for(target, answered.as_ref())
            .map(|anchor| &anchor.prior);
        let longer_prior = prior
            .map(|prior| prior.items)
            .filter(|prior| *prior > items);
        let prefix = if longer_prior.is_some() {
            None
        } else {
            self.prefix(request, target, answered.as_ref())
        };
        Ok(Some(SuffixSizing {
            units: Units::of(request)?,
            bytes: context_bytes(request),
            images: image_tokens(request),
            prefix,
            calibration: self.calibration_read(target, answered.as_ref()),
            items,
            longer_prior,
        }))
    }

    /// What [`Self::estimate`] would count for `request`, without recording
    /// it: the exact count a sized suffix is finally checked against.
    pub fn judge(
        &self,
        request: &ProviderRequest,
        target: &grapt_types::ResolvedModelTarget,
        confirmed: Option<u64>,
    ) -> Result<Estimate, ContextFailure> {
        let units = Units::of(request)?;
        let answered = self.answered(target, confirmed);
        let estimate = self.judged(request, units, target, answered.as_ref())?;
        if exceeds_read_bound(request) {
            return Err(ContextFailure::CompactionFailed);
        }
        Ok(estimate)
    }

    /// The previous request, once `confirmed` plausibly answers it on `target`.
    fn answered(
        &self,
        target: &grapt_types::ResolvedModelTarget,
        confirmed: Option<u64>,
    ) -> Option<Anchor> {
        let prior = self.previous.as_ref()?;
        if !prior.target.matches(target) {
            return None;
        }
        Anchor::new(prior.clone(), confirmed?)
    }

    /// The newest answer on `target`: `answered`, one not folded in yet, or
    /// the one kept.
    fn anchor_for<'a>(
        &'a self,
        target: &grapt_types::ResolvedModelTarget,
        answered: Option<&'a Anchor>,
    ) -> Option<&'a Anchor> {
        answered.or_else(|| {
            let kept = self.anchor.as_ref();
            kept.filter(|anchor| anchor.prior.target.matches(target))
        })
    }

    /// The newest answer's confirmed input and local units, when `request`
    /// repeats the request it answered.
    fn prefix(
        &self,
        request: &ProviderRequest,
        target: &grapt_types::ResolvedModelTarget,
        answered: Option<&Anchor>,
    ) -> Option<(u64, Units)> {
        self.anchor_for(target, answered)
            .filter(|anchor| anchor.prior.prefix_of(request))
            .map(|anchor| (anchor.calibration.confirmed, anchor.prior.units))
    }

    fn calibration_read(
        &self,
        target: &grapt_types::ResolvedModelTarget,
        answered: Option<&Anchor>,
    ) -> Option<Calibration> {
        answered
            .map(|anchor| &anchor.calibration)
            .or(self.calibration.as_ref())
            .and_then(|calibration| calibration.for_target(target))
    }

    fn judged(
        &self,
        request: &ProviderRequest,
        units: Units,
        target: &grapt_types::ResolvedModelTarget,
        answered: Option<&Anchor>,
    ) -> Result<Estimate, ContextFailure> {
        let prefix = self.prefix(request, target, answered);
        let calibration = self.calibration_read(target, answered);
        if let Some(estimate) = scaled(units, prefix, calibration.as_ref())? {
            return Ok(estimate);
        }
        let encoding = self.recovery_encoding.as_ref();
        Ok(Estimate {
            tokens: encoding.map_or(Ok(units.uncalibrated()), |encoding| {
                encoded_tokens(encoding, request)
            })?,
            basis: EstimateBasis::Estimated,
        })
    }
}

/// `units` at the confirmed prefix or the calibration, or `None` when
/// neither applies and the uncalibrated count stands.
fn scaled(
    units: Units,
    prefix: Option<(u64, Units)>,
    calibration: Option<&Calibration>,
) -> Result<Option<Estimate>, ContextFailure> {
    Ok(match (prefix, calibration) {
        (Some((confirmed, previous)), calibration) => {
            let suffix = units.since(previous)?;
            let suffix = match calibration {
                Some(calibration) => calibration.units_tokens(suffix)?,
                None => suffix.uncalibrated(),
            };
            Some(Estimate {
                tokens: confirmed
                    .checked_add(suffix)
                    .ok_or(ContextFailure::CompactionFailed)?,
                basis: EstimateBasis::ConfirmedPrefix,
            })
        }
        (None, Some(calibration)) => Some(Estimate {
            tokens: calibration.units_tokens(units)?,
            basis: calibration.basis(),
        }),
        (None, None) => None,
    })
}

/// One request measured once, then counted with each candidate run of user
/// messages appended, exactly as [`Accounting::estimate`] would count the
/// longer request, without encoding or copying it again.
#[derive(Debug, Clone)]
pub struct SuffixSizing {
    units: Units,
    bytes: crate::continuation::rows::ContextBytes,
    images: u64,
    prefix: Option<(u64, Units)>,
    calibration: Option<Calibration>,
    items: usize,
    /// The length of the previous, longer request the provider confirmed.
    longer_prior: Option<usize>,
}

impl SuffixSizing {
    /// The count with `messages` appended as user messages, and the fewest
    /// tokens those units could plausibly charge. Past the history read
    /// bound it fails as [`Accounting::estimate`] does.
    pub fn with_messages(&self, messages: &[String]) -> Result<(Estimate, u64), ContextFailure> {
        let mut units = self.units;
        let mut bytes = self.bytes;
        for message in messages {
            units.text = (units.text)
                .checked_add(message_charge(message)?)
                .ok_or(ContextFailure::CompactionFailed)?;
            bytes.text = bytes.text.saturating_add(message.len());
        }
        if bytes.exceeds_bound() {
            return Err(ContextFailure::CompactionFailed);
        }
        let estimate = scaled(units, self.prefix, self.calibration.as_ref())?.unwrap_or(Estimate {
            tokens: units.uncalibrated(),
            basis: EstimateBasis::Estimated,
        });
        Ok((estimate, densest_with(self.images, units.total())))
    }

    /// The densest bound of `units` of the measured request with messages
    /// appended, `charged` of its image tokens counted apart.
    pub fn densest_beside(&self, units: u64, charged: u64) -> u64 {
        densest_with(self.images.saturating_sub(charged), units)
    }

    /// Whether `messages` bring the request to the length of a longer one
    /// the provider confirmed, which it may then repeat exactly. Only the
    /// exact count, [`Accounting::judge`], reads that confirmed prefix.
    pub fn may_repeat_prior(&self, messages: &[String]) -> bool {
        self.longer_prior
            .is_some_and(|prior| self.items.saturating_add(messages.len()) >= prior)
    }
}

#[cfg(test)]
fn test_projection_target() -> Result<grapt_types::ResolvedModelTarget, String> {
    use grapt_types::{
        AccountId, BaseModelId, CredentialVersion, ModelCatalog, ModelCatalogRecord,
        ModelCatalogVersion, ModelFamilyId, ModelId, ModelRegistry, ModelRouteId, PolicyVersion,
        ProviderId, RoutingRequest,
    };
    let provider = ProviderId::new("openai").ok_or("provider identity was refused")?;
    let model = ModelId::new("gpt-5-codex").ok_or("model identity was refused")?;
    let base = BaseModelId::new("gpt-5-codex").ok_or("base-model identity was refused")?;
    let model_family = ModelFamilyId::new("openai").ok_or("model-family identity was refused")?;
    let version = ModelCatalogVersion::new("real-model-headless-test")
        .ok_or("catalog version was refused")?;
    let catalog = ModelCatalog::load(
        version,
        vec![ModelCatalogRecord::new(
            provider.clone(),
            model.clone(),
            base,
            model_family,
            None,
        )],
    )
    .ok_or("catalog was refused")?;
    let route = ModelRouteId::new("route_product").ok_or("route identity was refused")?;
    let account = AccountId::new("acct_product").ok_or("account identity was refused")?;
    let credential_version =
        CredentialVersion::new("v1").ok_or("credential version was refused")?;
    let policy = PolicyVersion::new("policy_product").ok_or("policy identity was refused")?;
    ModelRegistry::install(catalog)
        .issue(
            &provider,
            &model,
            None,
            RoutingRequest {
                route,
                account,
                credential_version,
                policy,
            },
        )
        .map_err(|error| format!("target issuance refused: {error:?}"))
}

#[cfg(test)]
mod calibration_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_provider::{InputMessage, MessageRole, PhysicalAttemptAuthoritySnapshot};

    fn request() -> Result<ProviderRequest, String> {
        let target = test_projection_target()?;
        let mut builder = PhysicalAttemptAuthoritySnapshot::builder();
        builder.model(target).map_err(|error| error.to_string())?;
        let authority = builder.build().map_err(|error| error.to_string())?;
        Ok(ProviderRequest::ChatGptCodex(
            grapt_provider::ChatGptCodexRequest {
                model: authority.model().model_ref().clone(),
                input: vec![CodexInputItem::Message(InputMessage {
                    role: MessageRole::User,
                    content: "é".repeat(2000),
                })],
                prompt_cache_key: None,
                tools: Vec::new(),
                web_search: None,
                tool_choice: None,
                reasoning: Default::default(),
                turn: Default::default(),
            },
        ))
    }

    #[test]
    fn the_densest_size_keeps_image_charges_whole() -> Result<(), String> {
        let mut request = request()?;
        let ProviderRequest::ChatGptCodex(codex) = &mut request else {
            return Err("fixture family".into());
        };
        let images =
            grapt_provider::InputImages::try_new(vec![grapt_provider::InputImage::try_new(
                grapt_provider::ImageMedia::Png,
                "YWJj".into(),
                grapt_provider::ImageDetail::High,
                800,
                600,
            )
            .map_err(|error| error.to_string())?])
            .map_err(|error| error.to_string())?;
        let charged = images.estimated_tokens();
        codex.input.push(CodexInputItem::ImageUser {
            text: grapt_provider::CodexToolText::try_new("describe".into())
                .map_err(|error| error.to_string())?,
            images,
        });
        let units = estimate(&request).map_err(|error| format!("{error:?}"))?;
        assert_eq!(
            densest(&request, units),
            (units - charged).div_ceil(MAX_ESTIMATED_PER_CONFIRMED) + charged
        );
        Ok(())
    }

    /// Vertex sends the session context beside its cached system prefix as
    /// the Anthropic API does, so admission charges it there too.
    #[test]
    fn the_uncached_system_suffix_is_charged_on_vertex_anthropic() -> Result<(), String> {
        let target = test_projection_target()?;
        let model = target.model_ref();
        let suffix = "Session ID: ses_vertex_suffix ".repeat(64);
        let bound = grapt_provider::MaxOutputTokens::new(8192).ok_or("bound")?;
        let messages = |suffix: Option<String>| grapt_provider::AnthropicMessagesRequest {
            web_search: None,
            uncached_system_suffix: suffix,
            effort: grapt_provider::EffortPolicy::default(),
            instruction_mode: grapt_provider::AnthropicInstructionMode::CurrentPrefix,
            model: model.clone(),
            messages: vec![CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: "continue".into(),
            })],
            max_tokens: bound,
            thinking: None,
            prompt_cache: grapt_provider::AnthropicPromptCache::StablePrefix {
                conversation: grapt_types::PromptCacheTtl::FiveMinutes,
            },
            tools: Vec::new(),
            tool_choice: None,
        };
        let units = |wrap: fn(_) -> ProviderRequest, suffix: Option<&str>| {
            estimate(&wrap(messages(suffix.map(str::to_owned)))).map_err(|e| format!("{e:?}"))
        };
        let vertex = units(ProviderRequest::VertexAnthropic, Some(&suffix))?;
        let bare = units(ProviderRequest::VertexAnthropic, None)?;
        assert_eq!(vertex, bare + suffix.len() as u64 + 64);
        assert_eq!(
            vertex,
            units(ProviderRequest::AnthropicMessages, Some(&suffix))?
        );
        Ok(())
    }

    #[test]
    fn native_search_is_charged_before_first_request_admission() -> Result<(), String> {
        let mut request = request()?;
        let before = estimate(&request).map_err(|error| format!("{error:?}"))?;
        let spec = grapt_provider::WebSearchSpec::new(grapt_provider::WebSearchAccess::Live);
        let extra = spec.encoded_bytes() as u64 + 128;
        let ProviderRequest::ChatGptCodex(codex) = &mut request else {
            return Err("fixture family".into());
        };
        codex.web_search = Some(spec);
        assert_eq!(
            estimate(&request).map_err(|error| format!("{error:?}"))?,
            before + extra
        );
        Ok(())
    }

    #[test]
    fn cr_reserve_and_headroom_apply_at_exact_threshold_and_small_budget() {
        let reserve = OUTPUT_RESERVE;
        let budget = 32_000;
        let threshold = budget - u64::from(reserve) - HEADROOM;
        assert!(fits(threshold - 1, reserve, budget));
        assert!(!envelope_fits(threshold - 1, reserve, budget));
        let envelope = threshold - u64::from(summary_output_reserve(budget));
        assert!(envelope_fits(envelope - 1, reserve, budget));
        assert!(!envelope_fits(envelope, reserve, budget));
        assert!(!fits(threshold, reserve, budget));
        assert!(!fits(threshold + 1, reserve, budget));
        assert!(!fits(0, reserve, 100));
        assert!(!fits(u64::MAX, reserve, budget));
    }

    #[test]
    fn a_switched_target_is_judged_at_the_last_measured_ratio_until_it_reports(
    ) -> Result<(), String> {
        let request = request()?;
        let first = test_projection_target()?;
        let switched = test_projection_target()?;
        let raw = estimate(&request).map_err(|error| format!("{error:?}"))?;
        let mut accounting = Accounting::default();
        accounting
            .estimate(&request, &first, None)
            .map_err(|error| format!("{error:?}"))?;
        accounting.admitted(&grapt_types::PhysicalAttemptId::new("cr-switch").ok_or("attempt")?);
        // The first target measured four local units per token.
        accounting
            .estimate(&request, &first, Some(raw / 4))
            .map_err(|error| format!("{error:?}"))?;
        assert_eq!(
            accounting.estimate(&request, &switched, None),
            Ok(Estimate {
                tokens: raw / 4,
                basis: EstimateBasis::Provisional,
            }),
            "a switched target fell back to raw local units"
        );
        Ok(())
    }

    /// What a planner sizes optional mail with is exactly what admission
    /// counts for the longer request, on each basis, without recording it.
    #[test]
    fn suffix_sizing_counts_what_estimate_counts_for_the_longer_request() -> Result<(), String> {
        let error = |error: ContextFailure| format!("{error:?}");
        let target = test_projection_target()?;
        let base = request()?;
        let mail = vec!["mail ".repeat(100), "\u{e9}".repeat(50)];
        let with_mail = |request: &ProviderRequest| {
            let mut longer = request.clone();
            input_mut(&mut longer).extend(mail.iter().map(|content| {
                CodexInputItem::Message(InputMessage {
                    role: MessageRole::User,
                    content: content.clone(),
                })
            }));
            longer
        };
        let mut accounting = Accounting::default();
        let check = |accounting: &mut Accounting,
                     request: &ProviderRequest,
                     confirmed: Option<u64>,
                     basis: EstimateBasis|
         -> Result<(), String> {
            let sizing = accounting
                .suffix_sizing(request, &target, confirmed)
                .map_err(error)?
                .ok_or("sizing")?;
            let (sized, densest_units) = sizing.with_messages(&mail).map_err(error)?;
            let longer = with_mail(request);
            assert_eq!(sized.basis, basis);
            assert_eq!(
                densest_units,
                densest(&longer, estimate(&longer).map_err(error)?)
            );
            assert_eq!(Ok(sized), accounting.judge(&longer, &target, confirmed));
            assert_eq!(Ok(sized), accounting.estimate(&longer, &target, confirmed));
            Ok(())
        };
        check(&mut accounting, &base, None, EstimateBasis::Estimated)?;
        accounting.estimate(&base, &target, None).map_err(error)?;
        accounting.admitted(&grapt_types::PhysicalAttemptId::new("suffix").ok_or("attempt")?);
        check(
            &mut accounting,
            &base,
            Some(1000),
            EstimateBasis::ConfirmedPrefix,
        )?;
        let mut other = base.clone();
        input_mut(&mut other)[0] = CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: "another history".into(),
        });
        check(
            &mut accounting,
            &other,
            Some(1000),
            EstimateBasis::Calibrated,
        )?;
        let sizing = accounting
            .suffix_sizing(&base, &target, None)
            .map_err(error)?
            .ok_or("sizing")?;
        let past = ["x".repeat(crate::continuation::rows::MAX_CONTEXT_BYTES)];
        assert_eq!(
            sizing.with_messages(&past),
            Err(ContextFailure::CompactionFailed)
        );
        accounting.set_recovery_encoding(Some(grapt_provider::RequestEncoding::default()));
        assert!(accounting
            .suffix_sizing(&base, &target, None)
            .map_err(error)?
            .is_none());
        Ok(())
    }

    #[test]
    fn cr_usage_discounts_only_the_exact_confirmed_prefix() -> Result<(), String> {
        let prior = request()?;
        let target = test_projection_target()?;
        let raw = estimate(&prior).map_err(|error| format!("{error:?}"))?;
        assert_eq!(raw, 4320);
        let mut accounting = Accounting::default();
        assert_eq!(
            accounting.estimate(&prior, &target, Some(99)),
            Ok(Estimate {
                tokens: raw,
                basis: EstimateBasis::Estimated,
            })
        );
        let attempt = grapt_types::PhysicalAttemptId::new("cr-prefix").ok_or("attempt")?;
        accounting.admitted(&attempt);
        let mut next = prior.clone();
        let ProviderRequest::ChatGptCodex(request) = &mut next else {
            return Err("fixture family".into());
        };
        request.input.push(CodexInputItem::Message(InputMessage {
            role: MessageRole::Assistant,
            content: "done".into(),
        }));
        assert_eq!(
            accounting.estimate(&next, &target, Some(99)),
            Ok(Estimate {
                tokens: raw + 4 + 64,
                basis: EstimateBasis::Estimated,
            }),
            "too small a count to be the whole prefix discounted it"
        );
        let confirmed = raw.div_ceil(4);
        let suffix = (4 + 64) * confirmed;
        for read in [Some(confirmed), None] {
            assert_eq!(
                accounting.estimate(&next, &target, read),
                Ok(Estimate {
                    tokens: confirmed + suffix.div_ceil(raw),
                    basis: EstimateBasis::ConfirmedPrefix,
                }),
                "{read:?}"
            );
        }
        let replacement = test_projection_target()?;
        assert_eq!(
            accounting.estimate(&next, &replacement, Some(confirmed)),
            Ok(Estimate {
                tokens: ((raw + 4 + 64) * confirmed).div_ceil(raw),
                basis: EstimateBasis::Provisional,
            })
        );
        let mut binding = TargetKey::new(&target);
        binding.route = grapt_types::ModelRouteId::new("changed-route").ok_or("route")?;
        assert!(!binding.matches(&target));
        let mut binding = TargetKey::new(&target);
        binding.account = grapt_types::AccountId::new("changed-account").ok_or("account")?;
        assert!(!binding.matches(&target));
        let mut binding = TargetKey::new(&target);
        binding.credential =
            grapt_types::CredentialVersion::new("changed-credential").ok_or("credential")?;
        assert!(!binding.matches(&target));
        let mut binding = TargetKey::new(&target);
        binding.policy = grapt_types::PolicyVersion::new("changed-policy").ok_or("policy")?;
        assert!(!binding.matches(&target));
        let ProviderRequest::ChatGptCodex(request) = &mut next else {
            return Err("fixture family".into());
        };
        request.input[0] = CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: "superseding instruction".into(),
        });
        assert_eq!(
            accounting.estimate(&next, &target, Some(99)),
            estimate(&next).map(|units| Estimate {
                tokens: (units * confirmed).div_ceil(raw),
                basis: EstimateBasis::Calibrated,
            })
        );
        Ok(())
    }
}
