//! Summary and rebuilt-context budgeting beside the admission snapshot.
use super::sizing::{summary_output_reserve, HEADROOM};
use super::*;

impl DiagnosisSlot {
    /// Tokens of a normal window a summary request leaves for its output and framing.
    pub const SUMMARY_RESERVE: u64 = 16_384;

    /// Tokens reserved for a summary request's output and framing in a
    /// `context_tokens` window. Keeps [`Self::SUMMARY_RESERVE`] on 32K+ windows
    /// and scales beside [`summary_output_reserve`] and [`HEADROOM`] on smaller
    /// windows so 16K–24K models still have budget for quoted history.
    pub fn summary_reserve(context_tokens: u64) -> u64 {
        if context_tokens >= Self::SUMMARY_RESERVE * 2 {
            return Self::SUMMARY_RESERVE;
        }
        let floor = u64::from(summary_output_reserve(context_tokens))
            .saturating_add(HEADROOM)
            .saturating_add(512);
        let smooth = context_tokens.saturating_sub(Self::SUMMARY_RESERVE);
        Self::SUMMARY_RESERVE.min(floor.max(smooth))
    }

    /// Why `request`, a summary request, does not fit `budget` with the
    /// summary's output reserve, or `None` when it does. It is counted as its
    /// own payload is sized: local units at the same-target calibration's
    /// conservative bound, the inverse of [`Self::summary_bytes`], so a
    /// payload that fills the window is admitted. Judging it at the observed
    /// ratio while packing at the margin would refuse every filled payload.
    /// A summary request is judged in tokens, never in raw local units, which
    /// run several times the tokens on prose-heavy history.
    pub fn summary_overflow(
        &self,
        request: &ProviderRequest,
        budget: u64,
    ) -> Result<Option<String>, ContextFailure> {
        let (calibration, encoding) = {
            let state = super::lock(&self.0);
            (state.calibration.clone(), state.encoding.clone())
        };
        let full = estimate(request)?;
        let (count, basis) = match calibration {
            Some(calibration) => (calibration.charge(full)?, "calibrated"),
            None => (
                encoding.as_ref().map_or(Ok(full), |encoding| {
                    encoding
                        .estimate(request)
                        .map_err(|_| ContextFailure::CompactionFailed)
                })?,
                "uncalibrated: no provider usage observed yet; encoded request bytes",
            ),
        };
        let reserve = if request.family().is_anthropic() {
            output_reserve(request, budget)
        } else {
            summary_output_reserve(budget)
        };
        Ok((!fits(count, reserve, budget)).then(|| {
            format!("{basis} count {count} plus output reserve exceeds the {budget}-token budget")
        }))
    }

    /// `warm_plan` appends only the summary task to our exact coding request.
    /// Keep its admitted prefix charge; re-counting the whole prefix would
    /// refuse a cache-warm summary that fits. The coding request's admitted
    /// count is judged at the observed ratio, so this extends the same number
    /// the provider confirmed rather than a margin-inflated one.
    pub fn warm_summary_overflow(
        &self,
        request: &ProviderRequest,
        budget: u64,
    ) -> Result<Option<String>, ContextFailure> {
        // Without measured usage the prefix is not a token observation. Count
        // this exact serialized request rather than extending a guessed prefix.
        if super::lock(&self.0).calibration.is_none() {
            return self.summary_overflow(request, budget);
        }
        let (count, calibrated) = {
            let state = super::lock(&self.0);
            let count = state
                .request
                .as_ref()
                .and_then(|coding| coding.tokens.map(|tokens| (coding, tokens)))
                .map(|(coding, tokens)| {
                    let suffix = estimate(request)?
                        .checked_sub(estimate(&coding.request)?)
                        .ok_or(ContextFailure::CompactionFailed)?;
                    // The appended summary task is new local content, so it is
                    // judged at the same observed ratio as the prefix count.
                    let suffix = state
                        .calibration
                        .as_ref()
                        .map_or(Ok(suffix), |calibration| calibration.tokens(suffix))?;
                    tokens
                        .checked_add(suffix)
                        .ok_or(ContextFailure::CompactionFailed)
                })
                .transpose()?;
            (count, state.calibration.is_some())
        };
        let Some(count) = count else {
            return self.summary_overflow(request, budget);
        };
        Ok(
            (!fits(count, summary_output_reserve(budget), budget)).then(|| {
                let basis = if calibrated {
                    "admitted prefix"
                } else {
                    "uncalibrated: no provider usage observed yet"
                };
                format!(
                    "{basis} count {count} plus output reserve exceeds the {budget}-token budget"
                )
            }),
        )
    }

    /// The bytes a summary request's quoted history may hold in a
    /// `context_tokens` window. Before provider usage is observed that is one
    /// byte per token, as estimation charges. Once calibrated it is the
    /// calibrated charge inverted, so [`Self::summary_overflow`] still admits
    /// a payload that fills it (SC-COMPACT-01: one byte per token held the
    /// summary to about a fifth of the window on row A).
    pub fn summary_bytes(&self, context_tokens: u64) -> u64 {
        let tokens = context_tokens.saturating_sub(Self::summary_reserve(context_tokens));
        super::lock(&self.0)
            .calibration
            .as_ref()
            .map_or(tokens, |calibration| calibration.within(tokens))
    }

    /// Local units a working set can retain within its token budget, using
    /// the same conservative calibration as the rebuilt coding request.
    pub fn working_set_bytes(&self, tokens: u64) -> u64 {
        super::lock(&self.0)
            .calibration
            .as_ref()
            .map_or(tokens, |calibration| calibration.within(tokens))
    }

    /// The rebuilt coding request's admission count and its output reserve,
    /// counted as ordinary admission counts the request it becomes
    /// ([`Calibration::tokens`]), so a summary that admission would admit is
    /// never judged too large to keep. Uncalibrated, ordinary admission
    /// charges local units with their per-item framing, and recovery the
    /// encoded body; the rebuilt request is held to the larger, so whichever
    /// judges it next admits what this one accepted.
    pub fn rebuilt_estimate(
        &self,
        history: &[CodexInputItem],
        budget: u64,
    ) -> Result<Option<(u64, u32)>, ContextFailure> {
        self.estimate_rebuilt(history, None, true, false, budget)
    }

    /// [`Self::rebuilt_estimate`] for a compaction cut at `cut`: unknown-effect
    /// notices below `cut` are already consolidated into `history`'s boundary
    /// prefix and are not double-counted from the previous turn's overlay.
    pub fn rebuilt_estimate_at(
        &self,
        history: &[CodexInputItem],
        cut: Option<u64>,
        budget: u64,
    ) -> Result<Option<(u64, u32)>, ContextFailure> {
        self.estimate_rebuilt(history, cut, true, false, budget)
    }

    /// Estimate only the strictly mandatory protected minimum against `budget`,
    /// excluding pending optional operation mail and pre-cut unknown-effect notices.
    ///
    /// When uncalibrated (no observed provider usage yet), judges the minimum on
    /// the densest 8-bytes/token bound so `ContextUnfittable` is declared only
    /// when the protected minimum provably exceeds the model window.
    pub fn protected_minimum_estimate(
        &self,
        minimum: &[CodexInputItem],
        cut: Option<u64>,
        budget: u64,
    ) -> Result<Option<(u64, u32)>, ContextFailure> {
        self.estimate_rebuilt(minimum, cut, false, true, budget)
    }

    fn estimate_rebuilt(
        &self,
        history: &[CodexInputItem],
        cut: Option<u64>,
        include_mail: bool,
        densest_when_uncalibrated: bool,
        budget: u64,
    ) -> Result<Option<(u64, u32)>, ContextFailure> {
        let (request, calibration, encoding, normaliser) = {
            let state = super::lock(&self.0);
            (
                state.rebuildable(),
                state.calibration.clone(),
                state.encoding.clone(),
                state.normaliser.clone(),
            )
        };
        let Some(mut request) = request else {
            return Ok(None);
        };
        // Uncalibrated, admission charges what no compaction removes on the
        // densest bound. Where the instructions and tools before the history
        // leave too little room for the budgeted summary at a unit per byte, the
        // rebuilt request credits them the same way as admission.
        let envelope = {
            let mut envelope = request.request.clone();
            input_mut(&mut envelope).truncate(request.history_start);
            let units = estimate(&envelope)?;
            if envelope_fits(units, output_reserve(&envelope, budget), budget) {
                0
            } else {
                units.saturating_sub(super::densest(&envelope, units))
            }
        };
        rebuild(
            &mut request,
            history,
            cut,
            include_mail,
            normaliser.as_ref(),
        )?;
        let full = estimate(&request.request)?;
        let count = match (calibration, &encoding) {
            (Some(calibration), _) => calibration.tokens(full)?,
            (None, _) if densest_when_uncalibrated => super::densest(&request.request, full),
            (None, Some(encoding)) => full
                .max(
                    encoding
                        .estimate(&request.request)
                        .map_err(|_| ContextFailure::CompactionFailed)?,
                )
                .saturating_sub(envelope),
            (None, None) => full.saturating_sub(envelope),
        };
        Ok(Some((count, output_reserve(&request.request, budget))))
    }

    /// The encoded body bytes of the coding request `history` rebuilds, as
    /// send carries it, for a body limit the provider enforced below the
    /// window; `None` without an admission snapshot and its encoding.
    pub fn rebuilt_wire_bytes(
        &self,
        history: &[CodexInputItem],
    ) -> Result<Option<u64>, ContextFailure> {
        self.rebuilt_wire_bytes_at(history, None)
    }

    /// [`Self::rebuilt_wire_bytes`] filtering out pre-cut unknown-effect notices
    /// already consolidated into the compaction boundary at `cut`.
    pub fn rebuilt_wire_bytes_at(
        &self,
        history: &[CodexInputItem],
        cut: Option<u64>,
    ) -> Result<Option<u64>, ContextFailure> {
        let (request, encoding, normaliser) = {
            let state = super::lock(&self.0);
            (
                state.rebuildable(),
                state.encoding.clone(),
                state.normaliser.clone(),
            )
        };
        let (Some(mut request), Some(encoding)) = (request, encoding) else {
            return Ok(None);
        };
        rebuild(&mut request, history, cut, true, normaliser.as_ref())?;
        encoding
            .wire_bytes(&request.request)
            .map(Some)
            .map_err(|_| ContextFailure::CompactionFailed)
    }
}

/// The admitted request with its history replaced by `history`, beside
/// everything send adds to a durable conversation, its image input prepared
/// for the target as send prepares it, so a compaction is judged on the
/// request that will actually be sent.
fn rebuild(
    request: &mut super::diagnosis::CodingRequest,
    history: &[CodexInputItem],
    cut: Option<u64>,
    include_mail: bool,
    normaliser: Option<&InputNormaliser>,
) -> Result<(), ContextFailure> {
    let overlay = std::mem::take(&mut request.overlay);
    let unknown_notices = std::mem::take(&mut request.unknown_notices);
    let mail = if include_mail {
        std::mem::take(&mut request.mail)
    } else {
        Vec::new()
    };
    let input = input_mut(&mut request.request);
    if request.history_start > input.len() {
        return Err(ContextFailure::CompactionFailed);
    }
    input.truncate(request.history_start);
    input.extend_from_slice(history);
    input.extend(overlay);
    input.extend(
        unknown_notices
            .into_iter()
            .filter(|(seq, _)| cut.is_none_or(|from| *seq >= from))
            .map(|(_, item)| item),
    );
    input.extend(mail);
    if let Some(normalise) = normaliser {
        normalise(input.as_mut_slice())?;
    }
    Ok(())
}

impl super::diagnosis::DiagnosisState {
    /// The request a compaction's rebuilt request is sized from: the coding
    /// request, or else the trimmed request kept only for sizing, or else
    /// the instructions and tools of a plan refused before its request. Its
    /// leading instructions are those the next instruction epoch begins with.
    pub(super) fn rebuildable(&self) -> Option<super::diagnosis::CodingRequest> {
        let planned = self.request.as_ref().or(self.sizing.as_ref());
        let mut coding = planned.or(self.envelope.as_ref())?.clone();
        if let Some(tools) = &self.next_tools {
            coding.request.tools_mut().clone_from(tools);
        }
        // The envelope was recorded with the next epoch's instructions.
        if planned.is_some() {
            self.next_prefix.replace_in(&mut coding);
        }
        Some(coding)
    }
}

impl super::diagnosis::NextPrefix {
    /// Open `coding` as the next epoch does, once a hook has treated those
    /// instructions as it treated these: what it added stays, and an
    /// instruction it removed or rewrote is not sent again unless it changes.
    fn replace_in(&self, coding: &mut super::diagnosis::CodingRequest) {
        let input = input_mut(&mut coding.request);
        // A start past the input is refused when the history is replaced.
        if coding.history_start > input.len() {
            return;
        }
        let history = input.split_off(coding.history_start);
        let mut hooked: Vec<_> = self.open.iter().collect();
        let sent: Vec<_> = std::mem::take(input)
            .into_iter()
            .map(|item| {
                let at = hooked.iter().position(|open| **open == item);
                (at.map(|at| hooked.remove(at)).is_some(), item)
            })
            .collect();
        let (mut closing, mut next): (Vec<_>, Vec<_>) = (self.next.iter())
            .filter(|item| !hooked.contains(item))
            .cloned()
            .partition(runtime_context);
        for (replaced, item) in sent {
            if !replaced {
                input.push(item);
                continue;
            }
            input.append(&mut next);
            if runtime_context(&item) {
                input.append(&mut closing);
            }
        }
        input.append(&mut next);
        input.append(&mut closing);
        coding.history_start = input.len();
        input.extend(history);
        for update in &self.absorbed {
            if let Some(at) = coding.overlay.iter().position(|item| item == update) {
                coding.overlay.remove(at);
            }
        }
    }
}

fn runtime_context(item: &CodexInputItem) -> bool {
    matches!(item, CodexInputItem::Message(message)
        if message.role == grapt_provider::MessageRole::RuntimeContext)
}
