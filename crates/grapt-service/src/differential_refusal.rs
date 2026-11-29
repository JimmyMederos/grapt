//! Closed refusal vocabulary for the differential plan and host bounds.

use thiserror::Error;

use crate::receipt::AttachmentRefusal;
use crate::vocabulary::{BoundProvenance, DifferentialMatrix, HostBoundName, Operation};

/// Why the differential contract refused.
///
/// [`Attachment`](Self::Attachment) carries R4D-1's landed refusal unchanged —
/// this lane owns no second spelling of the attachment laws. Every other
/// variant is a law R4D-1 does not own.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DifferentialRefusal {
    /// An attachment-level law refused, in R4D-1's own words.
    #[error(transparent)]
    Attachment(#[from] AttachmentRefusal),

    /// The declared subset is narrower than the matrix's pinned minimum.
    #[error(
        "the {} matrix declares a subset missing {missing:?}: a matrix measured below its minimum subset claims parity it did not measure",
        matrix.label()
    )]
    MatrixSubsetIncomplete {
        matrix: DifferentialMatrix,
        missing: Vec<Operation>,
    },

    /// One operation appears twice in a declared subset.
    #[error(
        "the {} matrix declares {} twice: one operation cannot stand in for another",
        matrix.label(),
        operation.operation_id()
    )]
    OperationDeclaredTwice {
        matrix: DifferentialMatrix,
        operation: Operation,
    },

    /// A subset declared for one matrix was offered to a plan for another.
    #[error(
        "a subset declared for the {} matrix cannot be planned as {}: a matrix must be measured by its own subset",
        declared.label(),
        planned.label()
    )]
    SubsetDeclaredForAnotherMatrix {
        declared: DifferentialMatrix,
        planned: DifferentialMatrix,
    },

    /// The evidence offered belongs to a different matrix.
    #[error(
        "{} evidence cannot support a {} plan: each matrix carries its own evidence",
        evidence.label(),
        planned.label()
    )]
    MatrixEvidenceMismatch {
        planned: DifferentialMatrix,
        evidence: DifferentialMatrix,
    },

    /// A bound was not read from the host's own receipt.
    #[error(
        "the bound {} was {} rather than reported by the host receipt: a differential records the engine's bounds, it does not state them",
        name.field_name(),
        provenance.label()
    )]
    BoundNotReportedByHost {
        name: HostBoundName,
        provenance: BoundProvenance,
    },

    /// The host bound recording is missing at least one field.
    #[error(
        "the host bound recording is missing {missing:?}: an unrecorded bound is a gap, not a default"
    )]
    BoundSetIncomplete { missing: Vec<HostBoundName> },

    /// One bound was recorded twice.
    #[error(
        "the bound {} was recorded twice: one reading cannot stand in for another",
        name.field_name()
    )]
    BoundRecordedTwice { name: HostBoundName },

    /// A bound carries an empty rendering.
    #[error(
        "the bound {} was recorded with an empty rendering: an empty value records nothing while looking like a reading",
        name.field_name()
    )]
    BoundRenderingEmpty { name: HostBoundName },

    /// The engine came back with its instance identity intact.
    #[error(
        "the observed instance identity is unchanged across the boundary: an engine that kept its ServiceInstanceId did not restart"
    )]
    RestartKeptTheInstanceIdentity,

    /// The engine came back on a different slot.
    #[error(
        "the observed slot changed across the boundary: a different registration slot is a different service, not a restart"
    )]
    RestartChangedTheSlot,

    /// The engine came back with a different environment receipt.
    #[error(
        "the observed environment receipt changed across the boundary: an owner differing in environment is a replacement on the same slot, not a restart"
    )]
    RestartChangedTheEnvironment,

    /// The matrix evidence describes a service the plan did not admit.
    #[error(
        "the matrix evidence does not describe one engine this plan admitted: a restart or resume of some other service is not evidence about either engine under comparison"
    )]
    MatrixEvidenceNamesAnotherEngine,

    /// Resume evidence names an admitted owner as the wrong engine.
    #[error(
        "the resume evidence attributes an admitted owner receipt to an engine it was not admitted as: two halves agreeing on the wrong engine agree about nothing that matters"
    )]
    ResumeContradictsTheAdmittedPairing,

    /// Resume reused the pre-sleep receipt instead of re-admitting.
    #[error(
        "resume reused the recorded receipt: crossing a sleep boundary must re-admit from a fresh probe, not assume the recorded attachment survived"
    )]
    ResumeReusedTheRecordedReceipt,

    /// A long session declared an unbounded read count.
    #[error(
        "the long-session matrix declared zero maximum reads: `long` is stated in counts and bytes, and an unbounded count is not a bound"
    )]
    LongSessionReadsUnbounded,

    /// A long session declared an unbounded byte budget.
    #[error(
        "the long-session matrix declared zero maximum bytes: `long` is stated in counts and bytes, and an unbounded budget is not a bound"
    )]
    LongSessionBytesUnbounded,

    /// The plan does not return the selector to the retained engine.
    #[error(
        "the plan leaves the selector attached: a differential run must return the desktop to its retained engine, never strand it on one it was borrowing"
    )]
    LeavesSelectorAttached,
}

impl DifferentialRefusal {
    /// The stable label used in the corpus.
    ///
    /// The attachment case delegates to R4D-1's own label rather than minting a
    /// new word for a landed law. That delegation is the mechanical proof of
    /// the no-duplication claim: R4D-1's four refusal words reach this lane's
    /// projection unchanged, and no variant below re-spells one of them.
    pub fn label(&self) -> &'static str {
        match self {
            DifferentialRefusal::Attachment(inner) => inner.label(),
            DifferentialRefusal::MatrixSubsetIncomplete { .. } => "matrix-subset-incomplete",
            DifferentialRefusal::OperationDeclaredTwice { .. } => "operation-declared-twice",
            DifferentialRefusal::SubsetDeclaredForAnotherMatrix { .. } => {
                "subset-declared-for-another-matrix"
            }
            DifferentialRefusal::MatrixEvidenceMismatch { .. } => "matrix-evidence-mismatch",
            DifferentialRefusal::BoundNotReportedByHost { .. } => "bound-not-reported-by-host",
            DifferentialRefusal::BoundSetIncomplete { .. } => "bound-set-incomplete",
            DifferentialRefusal::BoundRecordedTwice { .. } => "bound-recorded-twice",
            DifferentialRefusal::BoundRenderingEmpty { .. } => "bound-rendering-empty",
            DifferentialRefusal::RestartKeptTheInstanceIdentity => {
                "restart-kept-the-instance-identity"
            }
            DifferentialRefusal::RestartChangedTheSlot => "restart-changed-the-slot",
            DifferentialRefusal::RestartChangedTheEnvironment => "restart-changed-the-environment",
            DifferentialRefusal::MatrixEvidenceNamesAnotherEngine => {
                "matrix-evidence-names-another-engine"
            }
            DifferentialRefusal::ResumeContradictsTheAdmittedPairing => {
                "resume-contradicts-the-admitted-pairing"
            }
            DifferentialRefusal::ResumeReusedTheRecordedReceipt => {
                "resume-reused-the-recorded-receipt"
            }
            DifferentialRefusal::LongSessionReadsUnbounded => "long-session-reads-unbounded",
            DifferentialRefusal::LongSessionBytesUnbounded => "long-session-bytes-unbounded",
            DifferentialRefusal::LeavesSelectorAttached => "leaves-selector-attached",
        }
    }

    /// How many distinct labels this contract can produce.
    pub const LABEL_COUNT: usize = 21;

    /// Every label this contract can produce, in [`label_index`](Self::label_index) order.
    ///
    /// # Why this exists, and why it is not just another hand-written list
    ///
    /// The R1 review falsified the previous completeness guard: the corpus test
    /// and the no-duplication test each compared against their *own* 18-entry
    /// literal, so a nineteenth variant with a label and no corpus row left the
    /// whole suite green. A literal that nothing derives from the enum cannot
    /// notice the enum growing.
    ///
    /// The binding is [`label_index`](Self::label_index), whose `match` is
    /// **exhaustive over both** this enum and the [`AttachmentRefusal`] it
    /// carries. A new variant in either one makes that match non-exhaustive and
    /// the **crate stops compiling** — so a law cannot be added without being
    /// given a label here, and `every_label_in_the_carrier_is_produced_by_a_real_variant`
    /// then forces the array to grow with it. That is a compile-time
    /// obligation, not a test that can be left un-run.
    ///
    /// `label()` deliberately keeps its own delegating `match` rather than being
    /// rewritten as `ALL_LABELS[self.label_index()]`: the delegation to R4D-1's
    /// `inner.label()` *is* the no-duplication proof and QS18 mutates exactly
    /// that arm. The two are cross-checked against each other by
    /// `the_carrier_and_the_label_agree_for_every_variant`, so they cannot drift
    /// apart silently.
    pub const ALL_LABELS: [&'static str; Self::LABEL_COUNT] = [
        // R4D-1's four, in its own spelling.
        "unattributed",
        "not-the-recorded-owner",
        "same-owner-on-both-sides",
        "same-selection-on-both-sides",
        // This lane's sixteen.
        "matrix-subset-incomplete",
        "operation-declared-twice",
        "subset-declared-for-another-matrix",
        "matrix-evidence-mismatch",
        "matrix-evidence-names-another-engine",
        "resume-contradicts-the-admitted-pairing",
        "bound-not-reported-by-host",
        "bound-set-incomplete",
        "bound-recorded-twice",
        "bound-rendering-empty",
        "restart-kept-the-instance-identity",
        "restart-changed-the-slot",
        "restart-changed-the-environment",
        "resume-reused-the-recorded-receipt",
        "long-session-reads-unbounded",
        "long-session-bytes-unbounded",
        "leaves-selector-attached",
    ];

    /// This refusal's position in [`ALL_LABELS`](Self::ALL_LABELS).
    ///
    /// The exhaustive match here is the compile-time obligation described on
    /// `ALL_LABELS`. Adding a variant to either this enum or [`AttachmentRefusal`]
    /// breaks it, which is the whole point: a law with no label and no corpus
    /// path must not be able to compile, let alone stay green.
    pub fn label_index(&self) -> usize {
        match self {
            DifferentialRefusal::Attachment(inner) => match inner {
                AttachmentRefusal::Unattributed => 0,
                AttachmentRefusal::NotTheRecordedOwner => 1,
                AttachmentRefusal::SameOwnerOnBothSides => 2,
                AttachmentRefusal::SameSelectionOnBothSides => 3,
            },
            DifferentialRefusal::MatrixSubsetIncomplete { .. } => 4,
            DifferentialRefusal::OperationDeclaredTwice { .. } => 5,
            DifferentialRefusal::SubsetDeclaredForAnotherMatrix { .. } => 6,
            DifferentialRefusal::MatrixEvidenceMismatch { .. } => 7,
            DifferentialRefusal::MatrixEvidenceNamesAnotherEngine => 8,
            DifferentialRefusal::ResumeContradictsTheAdmittedPairing => 9,
            DifferentialRefusal::BoundNotReportedByHost { .. } => 10,
            DifferentialRefusal::BoundSetIncomplete { .. } => 11,
            DifferentialRefusal::BoundRecordedTwice { .. } => 12,
            DifferentialRefusal::BoundRenderingEmpty { .. } => 13,
            DifferentialRefusal::RestartKeptTheInstanceIdentity => 14,
            DifferentialRefusal::RestartChangedTheSlot => 15,
            DifferentialRefusal::RestartChangedTheEnvironment => 16,
            DifferentialRefusal::ResumeReusedTheRecordedReceipt => 17,
            DifferentialRefusal::LongSessionReadsUnbounded => 18,
            DifferentialRefusal::LongSessionBytesUnbounded => 19,
            DifferentialRefusal::LeavesSelectorAttached => 20,
        }
    }
}
