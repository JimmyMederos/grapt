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

/// True when the strict non-compactable protected minimum of `request`
/// (envelope instructions/tools, a bounded floor for the governing objective,
/// and non-exchange active current-turn items — excluding all compactable
/// historical exchanges, text replies, generated prefixes, completed
/// current-turn exchanges, and pending mail) still cannot fit within the
/// model's real context window + output headroom (excluding the 90% ceiling
/// and `model_auto_compact_token_limit`), even under the densest token bound.
pub(super) fn floor_exceeds_window(
    request: &ProviderRequest,
    boundary: &RequestBoundary,
    budget: u64,
    encoding: &grapt_provider::RequestEncoding,
) -> bool {
    const OBJECTIVE_FLOOR_BYTES: usize = 256;
    let rows = admission::input(request);
    if boundary.history_start > boundary.protected_from || boundary.protected_from > rows.len() {
        return false;
    }
    let trailing_effort = rows.len() > boundary.protected_from
        && matches!(
            rows.last(),
            Some(grapt_provider::CodexInputItem::EffortUpdate(_))
        );
    let mail_start = rows
        .len()
        .saturating_sub(boundary.mail.len() + usize::from(trailing_effort))
        .max(boundary.protected_from);
    let mut strict = request.clone();
    let mut kept = Vec::with_capacity(
        boundary.history_start
            + 1
            + mail_start.saturating_sub(boundary.protected_from)
            + usize::from(trailing_effort),
    );
    kept.extend_from_slice(&rows[..boundary.history_start]);
    if let Some(primary) =
        boundary
            .provenance
            .primary_objective(rows, boundary.history_start, boundary.protected_from)
    {
        if let Some(item) = rows.get(primary) {
            kept.push(objective_floor_item(item, OBJECTIVE_FLOOR_BYTES));
        }
    }
    for (index, item) in rows
        .iter()
        .enumerate()
        .take(mail_start)
        .skip(boundary.protected_from)
    {
        if !crate::production::exchange(item) && !boundary.provenance.recorded.contains(&index) {
            kept.push(item.clone());
        }
    }
    if trailing_effort {
        if let Some(effort) = rows.last() {
            kept.push(effort.clone());
        }
    }
    *admission::input_mut(&mut strict) = kept;
    let Ok(tokens) = encoding.estimate(&strict) else {
        return false;
    };
    let reserve = admission::output_reserve(&strict, budget);
    let judged_floor = admission::densest(&strict, tokens);
    !admission::fits(judged_floor, reserve, budget)
}

fn objective_floor_item(
    item: &grapt_provider::CodexInputItem,
    max_bytes: usize,
) -> grapt_provider::CodexInputItem {
    use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
    match item {
        CodexInputItem::Message(message) if message.content.len() > max_bytes => {
            let cut = message.content.floor_char_boundary(max_bytes);
            CodexInputItem::Message(InputMessage {
                role: message.role,
                content: message.content[..cut].to_owned(),
            })
        }
        CodexInputItem::ImageUser { text, .. } => {
            let content = text.as_str();
            let cut = content.floor_char_boundary(max_bytes.min(content.len()));
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: content[..cut].to_owned(),
            })
        }
        _ => item.clone(),
    }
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
    pub(super) trailing: Option<grapt_provider::CodexInputItem>,
}

impl TrimFit {
    pub(in crate::production) fn with_trailing(
        mut self,
        trailing: Option<grapt_provider::CodexInputItem>,
    ) -> Self {
        self.trailing = trailing;
        self
    }

    /// Whether trim recovery brings the request with `messages` appended
    /// within its limit and the history read bound. The floor rules a run
    /// out cheaply; only one it leaves is projected in full.
    pub(in crate::production) fn admits(&self, messages: &[String]) -> bool {
        let with = |request: &ProviderRequest| {
            let mut request = request.clone();
            let input = admission::input_mut(&mut request);
            ProductPlan::append_mail(input, messages);
            if let Some(trailing) = &self.trailing {
                input.push(trailing.clone());
            }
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
                messages.len() + usize::from(self.trailing.is_some()),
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
