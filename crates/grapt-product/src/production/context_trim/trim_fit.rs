//! Byte-charge helpers, trim-floor sizing, and agent-mail fit during trim recovery.

use grapt_provider::ProviderRequest;
use grapt_runtime::PlanRefusal;

use crate::continuation::admission;
use crate::production::{ProductPlan, RequestBoundary};

/// The credit a trim notice records below its window for a request that
/// encodes to `after` and that admission judged at `judged`: all admission
/// credited it, the envelope and the current input on the densest bound
/// among it, and never less than the envelope's own. A retry admission
/// sends within the window then always comes within the notice's budget.
pub(in crate::production) fn notice_credit(after: u64, judged: u64, envelope_credit: u64) -> u64 {
    envelope_credit.max(after.saturating_sub(judged))
}

/// Whether what precedes `history_start` in `request`, its instructions
/// and tools among it, alone fills `budget` beside the output reserve a unit
/// per byte, as a small window's can. Only then did the Session's first
/// request go out on the densest bound alone, so only then is the part of a
/// later one no compaction removes judged there too. The rebuilt request a
/// summary leaves credits the same envelope by the same test.
pub(super) fn envelope_fills(
    request: &ProviderRequest,
    history_start: usize,
    budget: Option<u64>,
) -> bool {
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

/// True when the protected-minimum `floor` (all optional exchanges, summary,
/// mail, failed prompts, references, and secondary retained prompts dropped)
/// still cannot fit within the model's real context window + output headroom
/// (excluding the 90% ceiling and `model_auto_compact_token_limit`), even
/// under the densest token bound.
pub(super) fn floor_exceeds_window(
    request: &ProviderRequest,
    boundary: &RequestBoundary,
    budget: u64,
    encoding: &grapt_provider::RequestEncoding,
) -> bool {
    let Ok(floor) = crate::context_projection::floor(
        request,
        boundary.history_start,
        boundary.protected_from,
        &boundary.provenance,
        crate::history_notices::CONTEXT_TRIM_LABEL,
        encoding,
    ) else {
        return false;
    };
    let Ok(tokens) = encoding.estimate(&floor) else {
        return false;
    };
    let reserve = admission::output_reserve(&floor, budget);
    let judged_floor = admission::densest(&floor, tokens);
    !admission::fits(judged_floor, reserve, budget)
}

/// Local units and the image tokens within them, charged a unit per byte
/// apart from the densest bound (`ContextAdmission::byte_charged`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::production) struct ByteCharge {
    pub(in crate::production) units: u64,
    pub(in crate::production) images: u64,
}

impl ByteCharge {
    /// What `items` charge; `None` past what a count can hold.
    pub(in crate::production) fn of<'a>(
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

    pub(super) fn plus(self, other: Self) -> Option<Self> {
        Some(Self {
            units: self.units.checked_add(other.units)?,
            images: self.images.saturating_add(other.images),
        })
    }
}

/// What a trimmed request must come within, and why.
pub(super) struct TrimBound {
    pub(super) limit: u64,
    pub(super) reserve: u64,
    /// Encoded bytes of instructions and tools the window bound credits.
    pub(super) envelope_credit: u64,
    /// Whether a refused body, not the window, sets `limit`.
    pub(super) body_binding: bool,
}

/// Encoded sizing sees what send carries: replays this protocol can never
/// send (a switched target's thinking) go here exactly as there, and the
/// boundary indexes follow the items they named.
pub(super) fn drop_unsendable(request: &mut ProviderRequest, boundary: &mut RequestBoundary) {
    let removed = grapt_provider::drop_foreign_replays(request);
    let shift = |index: usize| index - removed.partition_point(|at| *at < index);
    boundary.history_start = shift(boundary.history_start);
    boundary.protected_from = shift(boundary.protected_from);
    boundary.provenance = (boundary.provenance)
        .moved(|index| removed.binary_search(&index).is_err().then(|| shift(index)));
}

/// One request in trim recovery, against which each candidate run of agent
/// mail is judged as trim recovery will project the request carrying it.
pub(in crate::production) struct TrimFit {
    pub(super) base: ProviderRequest,
    pub(super) boundary: RequestBoundary,
    /// The smallest projection trim reaches without mail: no projection
    /// carrying mail comes below it with that mail appended.
    pub(super) floor: ProviderRequest,
    pub(super) limit: u64,
    pub(super) encoding: grapt_provider::RequestEncoding,
}

impl TrimFit {
    /// Whether trim recovery brings the request with `messages` appended
    /// within its limit and the history read bound. The floor rules a run
    /// out cheaply; only one it leaves is projected in full.
    pub(in crate::production) fn admits(&self, messages: &[String]) -> bool {
        let with = |request: &ProviderRequest| {
            let mut request = request.clone();
            ProductPlan::append_mail(admission::input_mut(&mut request), messages);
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

pub(in crate::production) fn refusal(detail: String) -> PlanRefusal {
    PlanRefusal::new(detail, None)
}
