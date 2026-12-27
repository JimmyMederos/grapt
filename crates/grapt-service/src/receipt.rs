//! What a health probe proved about a service's owner, and the refusals that
//! keep liveness from standing in for attribution.
//!
//! A health check that accepts any 2xx proves something listened at the
//! endpoint; it does not prove which engine answered. Attachment is therefore
//! admitted from an owner identity, never from liveness, with PID and endpoint
//! travelling as attributes so a reused PID cannot inherit ownership.

use grapt_types::service::OwnerReceipt;
use thiserror::Error;

/// What a health probe produced.
///
/// The two variants exist so that "the service answered" and "the service named
/// its owner" cannot be the same fact. A probe that only proves liveness has no
/// path to a receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// A 2xx answer that named no owner. Liveness without attribution.
    HealthyUnattributed,
    /// The service named the owner of its registration slot.
    Attributed(OwnerReceipt),
}

/// Why an attachment or a differential was refused.
///
/// Each variant is a distinct law. They are separate so a witness for one
/// cannot pass by tripping another — the failure classes this lane must keep
/// independent are exactly these.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AttachmentRefusal {
    /// A probe answered but named no owner, so nothing can be attributed to it.
    #[error(
        "the probe answered but named no owner: a health answer proves liveness, not which engine served it"
    )]
    Unattributed,
    /// The observed owner is not the one this receipt recorded.
    #[error(
        "the observed owner is not the owner this selection recorded: the recorded attachment is stale and must be re-admitted, not reused"
    )]
    NotTheRecordedOwner,
    /// Both sides of a differential name the same owner.
    #[error(
        "both sides of the differential name the same owner: this is one engine measured twice, not a comparison"
    )]
    SameOwnerOnBothSides,
    /// Both sides of a differential name the same engine.
    #[error(
        "both sides of the differential name the same engine selection: a differential compares two different engines"
    )]
    SameSelectionOnBothSides,
}

impl AttachmentRefusal {
    /// The stable label used in the projection and the corpus.
    ///
    /// Fixed independently of the variant names: a recorded refusal must keep
    /// meaning the same thing after a rename, and a reader comparing an old
    /// projection against a new build must not silently see a different word
    /// for the same law.
    pub fn label(&self) -> &'static str {
        match self {
            AttachmentRefusal::Unattributed => "unattributed",
            AttachmentRefusal::NotTheRecordedOwner => "not-the-recorded-owner",
            AttachmentRefusal::SameOwnerOnBothSides => "same-owner-on-both-sides",
            AttachmentRefusal::SameSelectionOnBothSides => "same-selection-on-both-sides",
        }
    }
}
