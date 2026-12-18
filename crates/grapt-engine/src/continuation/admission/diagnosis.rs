//! Admission diagnosis state and coding-request snapshots shared with compaction.

use grapt_provider::{CodexInputItem, ProviderRequest};
use std::sync::Arc;

use grapt_types::ContextFailure;

use super::sizing::{estimate, fits, input, SUMMARY_OUTPUT_RESERVE};
use super::Calibration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EstimateBasis {
    /// Provider-confirmed input for the exact prior request, plus a local
    /// estimate for the new suffix.
    ConfirmedPrefix,
    /// A local estimate scaled by this target's own confirmed usage.
    Calibrated,
    /// A local estimate scaled by another target's confirmed usage, standing
    /// in until this target reports its own. It is not evidence about this
    /// target's tokenizer, so a final refusal treats it as [`Self::Estimated`].
    Provisional,
    /// The uncalibrated byte bound.
    Estimated,
    StructuralWindow,
}

impl EstimateBasis {
    /// The durable descriptor records provenance, not method: a calibrated
    /// count is still a local estimate, so it keeps the existing vocabulary and
    /// no older reader is handed an unknown basis.
    pub const fn name(self) -> &'static str {
        match self {
            Self::ConfirmedPrefix => "confirmed-prefix",
            Self::Calibrated | Self::Provisional | Self::Estimated => "estimated",
            Self::StructuralWindow => "structural-window",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionDiagnosis {
    pub trigger: grapt_types::CompactionTrigger,
    pub estimate_basis: EstimateBasis,
    pub estimate: u64,
    pub budget: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Estimate {
    /// The request at this target's observed confirmed-per-estimated ratio,
    /// with no margin. Every admission decision reads this number: the window
    /// fit, the configured threshold, the project's 90% ceiling, the recorded
    /// coding-request count and therefore the summary budget.
    ///
    /// It is a local estimate, so it can under-count when content changed
    /// since the last observed request; the provider's own overflow
    /// classification recovers that with the Step's single rebuild. Charging
    /// the margin here instead compacted a session at about half its real
    /// usage and refused the cache-warm summary that would have fit;
    /// the margin survives only as the conservative payload bound in
    /// [`Calibration::charge`].
    pub tokens: u64,
    pub basis: EstimateBasis,
}

/// How send prepares the image input of a request for its target: a target
/// without image input gets a notice where the pixels were, and detail its
/// target cannot read falls back. A request a compaction rebuilds is prepared
/// the same way, so it is sized as it will be sent.
pub type InputNormaliser =
    Arc<dyn Fn(&mut [CodexInputItem]) -> Result<(), ContextFailure> + Send + Sync>;

#[derive(Clone, Default)]
pub struct DiagnosisSlot(pub(super) std::sync::Arc<std::sync::Mutex<DiagnosisState>>);

impl std::fmt::Debug for DiagnosisSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("DiagnosisSlot")
    }
}

#[derive(Clone, Default)]
pub(super) struct DiagnosisState {
    pub(super) diagnosis: Option<AdmissionDiagnosis>,
    pub(super) request: Option<CodingRequest>,
    /// The same-target calibration admission used, so the rebuilt request is
    /// judged by the rule that triggered its compaction.
    pub(super) calibration: Option<Calibration>,
    pub(super) encoding: Option<grapt_provider::RequestEncoding>,
    /// The request and calibration the previous plan sent, kept for one plan
    /// so a structural refusal, which plans no request, can stand on it.
    pub(super) previous: Option<(CodingRequest, Option<Calibration>)>,
    /// What this plan's request can carry, read before its history.
    pub(super) planned: Option<PlannedCoverage>,
    /// Whether `request` was admitted to be sent. Only a sent request is the
    /// prefix the provider holds; one refused at the threshold, or one reused
    /// for a refusal, is not kept.
    pub(super) sent: bool,
    pub(super) sent_wire_bytes: Option<u64>,
    pub(super) body_size_refused: Arc<std::sync::atomic::AtomicBool>,
    /// A trimmed request, kept only to size the request a compaction
    /// rebuilds from it. It stands for no contiguous history, so no summary
    /// extends it and nothing reuses its prefix.
    pub(super) sizing: Option<CodingRequest>,
    /// How send prepares image input for the plan's target.
    pub(super) normaliser: Option<InputNormaliser>,
}

/// The history a coding request can carry: nothing after the Session head
/// its plan read at, and nothing from the next input's ceiling on, which its
/// own context stops before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlannedCoverage {
    pub head: u64,
    pub ceiling: Option<u64>,
}

#[derive(Clone)]
pub(super) struct CodingRequest {
    pub(super) request: ProviderRequest,
    pub(super) history_start: usize,
    /// Admission's token charge, replaced by observed input once it is sent.
    pub(super) tokens: Option<u64>,
    /// [`DiagnosisState::planned`] of the plan that built it.
    pub(super) coverage: Option<PlannedCoverage>,
    /// What send adds beyond the durable conversation ([`DiagnosisSlot::record_overlay`]).
    pub(super) overlay: Vec<CodexInputItem>,
    /// Operation mail the request carries. Sending it makes it durable
    /// conversation, which the rebuilt history then carries itself.
    pub(super) mail: Vec<CodexInputItem>,
}

pub struct RequestSnapshot {
    request: Option<CodingRequest>,
    calibration: Option<Calibration>,
    encoding: Option<grapt_provider::RequestEncoding>,
}

impl std::fmt::Debug for RequestSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RequestSnapshot")
    }
}

impl DiagnosisSlot {
    pub fn request_snapshot(&self) -> RequestSnapshot {
        let state = super::lock(&self.0);
        RequestSnapshot {
            request: state.request.clone(),
            calibration: state.calibration.clone(),
            encoding: state.encoding.clone(),
        }
    }

    pub fn restore_request(&self, snapshot: RequestSnapshot) {
        let mut state = super::lock(&self.0);
        state.request = snapshot.request;
        state.calibration = snapshot.calibration;
        state.encoding = snapshot.encoding;
    }

    /// Start the next plan. The calibration describes a target, not the
    /// request, so it stays until [`Self::retarget`] reads it for the plan's
    /// target: a plan refused before admission records one would otherwise
    /// have its compaction judge history in raw local units. How send
    /// prepares image input describes the target too, and stays until the
    /// next plan records its own.
    pub fn clear(&self) {
        let mut state = super::lock(&self.0);
        let calibration = state.calibration.clone();
        let normaliser = state.normaliser.clone();
        let previous = if state.sent {
            state
                .request
                .take()
                .map(|request| (request, calibration.clone()))
        } else {
            None
        };
        *state = DiagnosisState {
            previous,
            calibration,
            normaliser,
            ..DiagnosisState::default()
        };
    }

    /// A structural refusal returns before any coding request is planned, so
    /// the compactor had none to extend: on row A all 12 compactions fell back
    /// from the provider's server-side compaction ("no coding request") and
    /// from the cache-warm summary to a cold one that read nothing from cache
    /// (SC-COMPACT-01). The request the previous plan recorded is the one the
    /// provider last received, and the summary window's cut never passes the
    /// opening of the response it produced, so it stands for that window. It
    /// serves this one refusal and is not kept past the next plan.
    pub fn reuse_previous_request(&self) {
        let mut state = super::lock(&self.0);
        if state.request.is_some() {
            return;
        }
        if let Some((request, calibration)) = state.previous.take() {
            state.request = Some(request);
            state.calibration = calibration;
        }
    }

    /// The planned request was admitted and goes to the provider. Its
    /// operation mail is reserved with it as durable conversation: a request
    /// rebuilt from that history carries the mail there, never again beside it.
    pub fn sent(&self) {
        let mut guard = super::lock(&self.0);
        let state = &mut *guard;
        state.sent = true;
        for request in [&mut state.request, &mut state.sizing]
            .into_iter()
            .flatten()
        {
            request.mail.clear();
        }
    }

    /// Whether the last planned coding request was actually sent to the provider.
    pub fn was_sent(&self) -> bool {
        super::lock(&self.0).sent
    }

    /// Remember the encoded wire size of the planned request independently of
    /// reusable history coverage (for example after request trimming discards
    /// the partial projection).
    pub fn record_wire_bytes(&self, bytes: u64) {
        super::lock(&self.0).sent_wire_bytes = Some(bytes);
    }

    pub fn sent_wire_bytes(&self) -> Option<u64> {
        super::lock(&self.0).sent_wire_bytes
    }

    pub fn body_size_refusal_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&super::lock(&self.0).body_size_refused)
    }

    pub fn was_body_size_refused(&self) -> bool {
        super::lock(&self.0)
            .body_size_refused
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn record(&self, diagnosis: AdmissionDiagnosis) {
        super::lock(&self.0).diagnosis = Some(diagnosis);
    }

    /// The route configuration, including service tier, used by the last plan.
    pub fn request_encoding(&self) -> Option<grapt_provider::RequestEncoding> {
        super::lock(&self.0).encoding.clone()
    }

    pub fn record_encoding(&self, encoding: grapt_provider::RequestEncoding) {
        super::lock(&self.0).encoding = Some(encoding);
    }

    /// How send prepares image input for this plan's target, which prepares
    /// a request a compaction rebuilds too.
    pub fn record_input_normaliser(&self, normaliser: InputNormaliser) {
        super::lock(&self.0).normaliser = Some(normaliser);
    }

    /// Read the kept calibration as `target`, which this plan issued, reads
    /// it: its own measurement, otherwise provisionally.
    pub fn retarget(&self, target: &grapt_types::ResolvedModelTarget) {
        let mut state = super::lock(&self.0);
        state.calibration = state
            .calibration
            .as_ref()
            .and_then(|calibration| calibration.for_target(target));
    }

    pub fn record_calibration(&self, calibration: Option<Calibration>) {
        super::lock(&self.0).calibration = calibration;
    }

    pub fn record_request(
        &self,
        request: &ProviderRequest,
        history_start: usize,
    ) -> Result<(), ContextFailure> {
        if history_start > input(request).len() {
            return Err(ContextFailure::CompactionFailed);
        }
        let mut state = super::lock(&self.0);
        let coverage = state.planned;
        state.request = Some(CodingRequest {
            request: request.clone(),
            history_start,
            tokens: None,
            coverage,
            overlay: Vec::new(),
            mail: Vec::new(),
        });
        Ok(())
    }

    /// Keep a trimmed `request` only to size what a compaction rebuilds from
    /// it: its instructions, tools and request shape, with what send adds
    /// beside its history. It grants no history coverage.
    pub fn record_sizing(
        &self,
        request: &ProviderRequest,
        history_start: usize,
        (overlay, mail): (Vec<CodexInputItem>, Vec<CodexInputItem>),
    ) -> Result<(), ContextFailure> {
        if history_start > input(request).len() {
            return Err(ContextFailure::CompactionFailed);
        }
        super::lock(&self.0).sizing = Some(CodingRequest {
            request: request.clone(),
            history_start,
            tokens: None,
            coverage: None,
            overlay,
            mail,
        });
        Ok(())
    }

    /// The items the recorded request carries beyond its durable
    /// conversation: instruction updates, effort updates, unknown-effect and
    /// background notices, turn context, hook annotations and notices, and
    /// cues; and apart from them its operation mail. The request a compaction
    /// leaves carries them again, so it is judged with them, exactly as send
    /// will build it; mail only until it is sent ([`Self::sent`]).
    pub fn record_overlay(&self, overlay: Vec<CodexInputItem>, mail: Vec<CodexInputItem>) {
        if let Some(request) = &mut super::lock(&self.0).request {
            request.overlay = overlay;
            request.mail = mail;
        }
    }

    /// The admitted count this plan judged its request by, never a margin
    /// above it: a margin-inflated number is not usage and must not stand in
    /// as the coding request's count for the warm summary budget.
    pub fn record_tokens(&self, count: u64, previous_input: Option<u64>) {
        let mut state = super::lock(&self.0);
        if let Some(request) = &mut state.request {
            request.tokens = Some(count);
        }
        if let (Some((request, _)), Some(tokens)) = (&mut state.previous, previous_input) {
            request.tokens = Some(tokens);
        }
    }

    /// A large new tool result can exceed even the compaction window. Use
    /// the last sent prefix instead; its coverage keeps the unseen tail exact.
    pub fn retain_fitting_request(&self, budget: u64) -> Result<(), &'static str> {
        let mut state = super::lock(&self.0);
        if state.request.is_none() && state.previous.is_none() {
            return Err("no coding request");
        }
        let encoding = state.encoding.clone();
        let fits_request = |request: &CodingRequest, calibration: Option<&Calibration>| {
            let count = match request.tokens {
                Some(count) => count,
                None => {
                    let full = estimate(&request.request)?;
                    match calibration {
                        Some(calibration) => calibration.tokens(full)?,
                        None => encoding.as_ref().map_or(Ok(full), |encoding| {
                            encoding
                                .estimate(&request.request)
                                .map_err(|_| ContextFailure::CompactionFailed)
                        })?,
                    }
                }
            };
            Ok::<_, ContextFailure>(fits(count, SUMMARY_OUTPUT_RESERVE, budget))
        };
        if let Some(request) = &state.request {
            if fits_request(request, state.calibration.as_ref())
                .map_err(|_| "coding request accounting failed")?
            {
                return Ok(());
            }
        }
        if let Some((mut request, calibration)) = state.previous.take() {
            if fits_request(&request, calibration.as_ref())
                .map_err(|_| "coding request accounting failed")?
            {
                // The previous request stands only for its history. What send
                // adds beside that history is this plan's: operation mail
                // pending now, and this turn's notices, hook notices, context
                // and cues, so the rebuilt request is judged with them.
                if let Some(current) = state.request.as_ref().or(state.sizing.as_ref()) {
                    request.overlay = current.overlay.clone();
                    request.mail = current.mail.clone();
                }
                state.request = Some(request);
                state.calibration = calibration;
                return Ok(());
            }
        }
        Err("coding request exceeds provider compaction budget")
    }

    /// What this plan's request can carry, read before its history.
    pub fn record_coverage(&self, coverage: Option<PlannedCoverage>) {
        super::lock(&self.0).planned = coverage;
    }

    /// What the coding request could carry, which bounds what a summary
    /// standing for it may claim to cover (the SC-COMPACT-01 fix 2 review hold).
    pub fn covered(&self) -> Option<PlannedCoverage> {
        super::lock(&self.0)
            .request
            .as_ref()
            .and_then(|coding| coding.coverage)
    }

    /// A request with history holes cannot stand for any contiguous durable
    /// prefix. Forget it and the previous-request fallback: only a new cold
    /// summary that quotes durable history may replace that history.
    pub fn discard_partial_projection(&self) {
        let mut state = super::lock(&self.0);
        state.request = None;
        state.previous = None;
        state.planned = None;
    }

    /// Forget the coding request, so no summary extends it.
    pub fn discard_request(&self) {
        super::lock(&self.0).request = None;
    }

    /// The last coding request admission planned, as it would be sent.
    pub fn coding_request(&self) -> Option<ProviderRequest> {
        super::lock(&self.0)
            .request
            .as_ref()
            .map(|coding| coding.request.clone())
    }

    pub fn matching(&self, trigger: grapt_types::CompactionTrigger) -> Option<AdmissionDiagnosis> {
        let mut diagnosis = super::lock(&self.0).diagnosis?;
        let structural = diagnosis.estimate_basis == EstimateBasis::StructuralWindow;
        if structural != (trigger == grapt_types::CompactionTrigger::StructuralBound) {
            return None;
        }
        diagnosis.trigger = trigger;
        Some(diagnosis)
    }
}
