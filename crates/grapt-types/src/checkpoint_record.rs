//! Provider-qualified checkpoint records, lanes and capture fidelity.

crate::id::opaque_id! {
    /// The external checkpoint provider's identity.
    CheckpointProviderId
}

crate::id::opaque_id! {
    /// The provider's exact contract/schema version.
    CheckpointProviderVersion
}

crate::id::opaque_id! {
    /// An immutable checkpoint record inside a provider.
    WorkspaceCheckpointId
}

crate::id::opaque_id! {
    /// A negotiated typed lane within a provider.
    CheckpointLaneId
}

/// A fully qualified reference to an immutable checkpoint record.
///
/// Provider identity and version travel with the checkpoint because the same
/// opaque id under a different provider or contract version is not the same
/// checkpoint. A Git commit, artifact, compaction or Session-fork identity
/// cannot be passed where this is required.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspaceCheckpointRef {
    provider: CheckpointProviderId,
    version: CheckpointProviderVersion,
    checkpoint: WorkspaceCheckpointId,
}

impl WorkspaceCheckpointRef {
    pub fn new(
        provider: CheckpointProviderId,
        version: CheckpointProviderVersion,
        checkpoint: WorkspaceCheckpointId,
    ) -> Self {
        Self {
            provider,
            version,
            checkpoint,
        }
    }

    pub fn provider(&self) -> &CheckpointProviderId {
        &self.provider
    }

    pub fn version(&self) -> &CheckpointProviderVersion {
        &self.version
    }

    pub fn checkpoint(&self) -> &WorkspaceCheckpointId {
        &self.checkpoint
    }
}

/// Why a capture could not represent every requested dimension exactly.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FidelityLoss {
    /// A requested lane is not supported by this provider version.
    LaneUnsupported { lane: CheckpointLaneId },
    /// Content was excluded by policy (for example secret redaction).
    PolicyExcluded,
    /// The provider truncated content at its own bound.
    ProviderTruncated,
}

/// How faithfully a capture represents the workspace.
///
/// `Degraded` always names its reason, so degraded coverage cannot be reported
/// as exact recovery coverage.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CheckpointFidelity {
    Exact,
    Degraded { reason: FidelityLoss },
}

impl CheckpointFidelity {
    pub fn is_exact(&self) -> bool {
        matches!(self, CheckpointFidelity::Exact)
    }
}
