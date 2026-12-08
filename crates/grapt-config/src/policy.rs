//! Effective authority for a physical attempt.
//!
//! The policy module builds a receipted graph for each physical attempt. It owns:
//!
//! - a versioned, domain-separated, length-delimited canonical encoding
//!   (private to the policy module) whose adversary is hash collision, not oracle byte-parity;
//! - a [`Secret`] type that yields NEITHER material nor a fingerprint. This
//!   line used to promise "only a fingerprint, never material", which had
//!   become exactly backwards: `fingerprint()` was a public raw SHA-256 of the
//!   secret — a stable offline equality oracle — and amendment 8.4 forbids it.
//!   It was removed; the doc had not caught up;
//! - an injected, owner-held [`ContributionAuthority`] that mints opaque
//!   [`ContributionId`]s for environment exposures;
//! - typed [`contributor`]s for models, credentials, plugin and MCP generations,
//!   permission decisions, tool visibility, and environment exposures;
//! - an immutable [`PhysicalAttemptAuthoritySnapshot`] and its content-addressed
//!   [`EffectiveGraphReceipt`], keyed by the existing
//!   [`grapt_types::EffectiveGraphId`]. The receipt exposes the graph identity.
//!
//! Policy uses the foundational types for authority and receipt identities.

pub use crate::{policy_authority as authority, policy_contributor as contributor};

pub use crate::policy_graph::{
    EffectiveGraphReceipt, PhysicalAttemptAuthoritySnapshot, PolicyError, SnapshotBuilder,
};
pub use crate::policy_prefix_identity::{
    PrefixCoordinates, PrefixIdentityAuthority, PrefixIdentityError, PreparedPrefixPart,
    VerifiedPrefixComparison,
};
pub use crate::policy_secret::Secret;
pub use authority::{AuthorityRealm, ContributionAuthority, ContributionId, KeyVersion};
pub use contributor::{
    CredentialFingerprint, EnvExposure, EnvVarName, PermissionDecision, PermissionScope,
    ServiceActivation, ServiceKind, ToolName, ToolVisibility,
};

// Re-export the model coordinate type so a caller building a graph does not
// need a direct grapt-types import for the model contributor.
pub use grapt_types::ModelRef;
