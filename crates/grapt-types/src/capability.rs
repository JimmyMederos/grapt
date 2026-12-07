//! Resolved capability identities, grant scopes and checkpoint restore authority.

pub use crate::effect_capability::{
    CapabilityId, EffectClass, EgressAuthority, EgressDestination, FilesystemAuthority, GrantScope,
    ProgramIdentity, RealizedEnforcement, ResolvedCapability,
};
pub use crate::model::target::ModelTargetCapabilityId;

/// The authority identity of one exact workspace-restore plan.
///
/// Nominally distinct from both [`CapabilityId`] and
/// [`ModelTargetCapabilityId`]. A restore plan is a governed compound
/// operation, not one of the ordinary effect classes, so a lease for either
/// namespace cannot be substituted for the other even when a future encoding
/// defect made their bytes collide.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CheckpointRestoreCapabilityId(String);

impl CheckpointRestoreCapabilityId {
    /// The single producer is the settled-plan constructor in
    /// `crate::checkpoint`; callers can inspect the identity they must have
    /// authorized but cannot author it from a string.
    pub(crate) fn from_canonical(canonical: String) -> Self {
        Self(canonical)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A non-clone authorization carried through exactly one checkpoint restore.
///
/// The checkpoint application is the sole caller of [`Self::issue_at_boundary`].
/// The workspace architecture gate rejects any second call site.
#[derive(Debug)]
pub struct CheckpointRestoreAuthorityLease {
    capability: CheckpointRestoreCapabilityId,
}

impl CheckpointRestoreAuthorityLease {
    /// Cross-crate owner seam for `grapt-checkpoint` after its explicit
    /// authority port approves the exact plan. This is intentionally absent
    /// from the crate-root re-exports; project source gates keep the one
    /// application owner exact.
    #[doc(hidden)]
    pub fn issue_at_boundary(capability: CheckpointRestoreCapabilityId) -> Self {
        Self { capability }
    }

    pub fn capability(&self) -> &CheckpointRestoreCapabilityId {
        &self.capability
    }

    pub fn consume(self) -> CheckpointRestoreCapabilityId {
        self.capability
    }
}

#[cfg(test)]
mod tests;
