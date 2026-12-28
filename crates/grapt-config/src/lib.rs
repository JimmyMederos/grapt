//! Strict, bounded decoding for user-authored configuration documents.
//!
//! Decode errors preserve the structured path to the invalid value.
//!
//! # What this crate owns TODAY
//!
//! [`bounds`] — named bound types with no `Default` and no free constructor.
//! [`document`] — the decoded shape: ordered objects, exact number literals,
//! `Null` as a value, byte spans, structured value paths. [`jsonc`] — the
//! decoder: JSON plus the comment and trailing-comma forms the oracle accepts.
//!
//! [`source_bounds`] — the bounds a discovery runs under, and the one check
//! that keeps a rank space large enough to number its slots injectively.
//! [`source`] — source custody: which slots exist, in what order, and what was
//! found at each.
//!
//! # What is absent, and why it is absent rather than missing
//!
//! The IA0-2 configuration lane exceeded L2's insertion ceiling, so the lane
//! was split. **U1a** is the decoder ([`bounds`], [`document`], [`jsonc`]).
//! **U1b1** is source custody ([`source_bounds`], [`source`]): discovery order,
//! slot-derived ranks, canonical path identity and bounded capture.
//!
//! **U1b2a** owns what sits on top of that census, and is PRESENT: [`ledger`]
//! (the document ledger, the invalid-contributor state, the retained source
//! census and the completeness boundary) and [`mod@resolve`] (ordered
//! contribution and provenance).
//!
//! With U1b2a landed this crate can say WHICH documents contribute, in what
//! order, from where, and whether the configuration is complete.
//!
//! **U1b2b** is holding a complete configuration ACROSS loads, and is PRESENT:
//! [`mod@reload`] (the configuration session, its monotone generation, and the
//! rule that a generation advances exactly once per complete load while a
//! refused reload changes nothing).
//!
//! With U1b2b landed a caller no longer gets one complete answer per `admit`
//! and is left to decide for itself what changed: it holds a session, asks it
//! to look again, and compares one number. What a session still does NOT do is
//! watch the filesystem or DIFF two configurations — both are documented, with
//! their reasons, in [`mod@reload`].
//!
//! # What this crate does NOT decide
//!
//! It does not MERGE. Folding the ordered contributions into one effective
//! value per setting is a domain question — whether two objects combine or the
//! nearer replaces, whether an array appends or replaces, whether a `null`
//! clears an inherited key — and merging is outside U1b's contract. Those
//! answers belong to the later policy/domain fold, which knows what each
//! setting means. This crate reports the ordered contributors and their
//! provenance and stops there, deliberately.
//!
//! `GRAPT_CONFIG_CONTENT` and the well-known integration configs are explicit
//! U1 debt owned by a later completion slice: both need the
//! variable-substitution seam, and the first ranks ABOVE every other source.
//!
//! # No panics
//!
//! There is no panicking path outside `#[cfg(test)]`. Every refusal is a typed
//! error: [`bounds::BoundRefusal`] and [`jsonc::JsoncError`]. Bounds, their
//! order, and what the byte cap does NOT claim are documented in [`jsonc`].

pub mod bounds;
pub mod document;
pub mod fallback;
pub mod jsonc;
pub mod ledger;
pub mod policy {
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
}
#[path = "policy/authority.rs"]
pub mod policy_authority;
#[path = "policy/contributor.rs"]
pub mod policy_contributor;
#[path = "policy/encoding.rs"]
mod policy_encoding;
#[path = "policy/graph.rs"]
mod policy_graph;
#[path = "policy/prefix_identity.rs"]
mod policy_prefix_identity;
mod policy_secret {
    //! Secret material handling.
    //!
    //! Master §8.4: "There is no public raw SHA-256 secret fingerprint or other
    //! stable offline equality oracle. Authority graphs name a credential
    //! record/version or a keyed opaque identity, never the raw-secret digest."
    //!
    //! This type previously exposed `fingerprint()`, a public raw SHA-256 of the
    //! material, and derived `PartialEq`/`Eq`. Together those were exactly the
    //! offline oracle the law forbids: anyone holding a candidate secret could
    //! digest it and compare, or compare two `Secret`s directly. Both are gone.
    //!
    //! `Secret` therefore:
    //!
    //! - has a `Debug` that redacts the material (no sentinel leaks through a
    //!   `{:?}` in a panic or trace),
    //! - is neither `Display` nor serializable,
    //! - has NO public digest, and NO `PartialEq`/`Eq`,
    //! - exposes its bytes only through one named read path for the code that
    //!   must actually send the credential.
    //!
    //! The effective graph names the owning [`grapt_types::CredentialRecordId`]
    //! and [`grapt_types::CredentialVersion`] instead. Rotation advances the
    //! version, which is what a graph receipt needs to observe; it never needs to
    //! observe the material.

    /// Opaque secret material.
    #[derive(Clone)]
    pub struct Secret(Vec<u8>);

    impl Secret {
        pub fn new(material: impl Into<Vec<u8>>) -> Self {
            Self(material.into())
        }

        /// The one named read path, for the transport that must actually present
        /// the credential. Deliberately not `Deref` and not `AsRef`, so a borrow
        /// cannot happen implicitly at an unintended call site.
        pub fn expose(&self) -> &[u8] {
            &self.0
        }
    }

    impl std::fmt::Debug for Secret {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            // No length, no prefix — nothing that narrows the material.
            f.write_str("Secret(<redacted>)")
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn debug_never_reveals_material_or_its_length() {
            let secret = Secret::new(b"api-key-material".to_vec());
            let rendered = format!("{secret:?}");
            assert_eq!(rendered, "Secret(<redacted>)");
            assert!(!rendered.contains("api-key"));
            assert!(!rendered.contains("16"));
        }

        #[test]
        fn the_named_read_path_is_the_only_route_to_material() {
            let secret = Secret::new(b"api-key-material".to_vec());
            assert_eq!(secret.expose(), b"api-key-material");
            // There is no `fingerprint()` and no `PartialEq`: a caller holding a
            // candidate secret cannot confirm a guess offline.
        }
    }
}
pub mod reload;
pub mod request_policy;
pub mod resolve;
pub mod service_tier {
    use std::ffi::OsStr;

    pub use grapt_types::service_tier::{InvalidServiceTier, ServiceTier, SERVICE_TIER_ENV};

    use crate::{ConfigValue, Resolution};

    /// Resolve the tier from an already approved profile and a caller-owned
    /// environment value. Validate the profile even when the environment wins.
    pub fn resolve_service_tier(
        profile: &Resolution<'_>,
        environment: Option<&OsStr>,
    ) -> Result<Option<ServiceTier>, InvalidServiceTier> {
        let configured = profile
            .contributions_at(&["service_tier"])
            .last()
            .map(|contribution| parse(contribution.value()))
            .transpose()?;
        environment
            .map(|value| value.to_str().ok_or(InvalidServiceTier)?.parse())
            .transpose()
            .map(|override_tier| override_tier.or(configured))
    }

    fn parse(value: &ConfigValue) -> Result<ServiceTier, InvalidServiceTier> {
        value.as_str().ok_or(InvalidServiceTier)?.parse()
    }
}
pub mod source;
pub mod source_bounds;

pub use bounds::{
    BoundRefusal, ConfigBounds, MaxAncestorDepth, MaxDocumentBytes, MaxDocumentNodes, MaxDocuments,
    MaxValueDepth,
};
pub use document::{
    ByteSpan, ConfigKey, ConfigNumber, ConfigValue, PathSegment, Redacted, Spanned, ValuePath,
};
pub use jsonc::{decode, JsoncError, JsoncErrorKind};
pub use ledger::{
    admit, CompleteLedger, ConfigLedger, ContributorState, IncompleteLedger, InvalidContributor,
    LedgerEntry, LedgerRefusal,
};
pub use reload::{ConfigSession, Generation, RefusedReload, ReloadRefusal};
pub use resolve::{resolve, Contribution, Provenance, Resolution};
pub use source::{
    discover, ConfigFileName, ConfigSourcePath, DeterministicSourceReader, DiscoveredSource,
    DiscoveryPlan, DiscoveryRefusal, PathRefusal, SourceCensus, SourceIoError, SourceOutcome,
    SourceProbe, SourceRank, SourceReader, SourceSlot, StdSourceReader,
};
pub use source_bounds::{MaxPathBytes, SourceBounds, SourceBoundsRefusal};
