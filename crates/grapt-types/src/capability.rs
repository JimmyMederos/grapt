//! Capability identity, grant scope lattice and the consuming authority lease.
//!
//! Law (`CORRECT`, Agency/Continuity Amendment §8.1-§8.3 and survey rows
//! C1/C4/C5/C7): the earlier "closed capability name plus `String` scope" is
//! superseded. A governed effect is identified from its *resolved*
//! security-relevant coordinates, not from a name a model can author.
//!
//! Three separate laws live here:
//!
//! 1. [`CapabilityId`] is **derived**, never authored. It has no public
//!    constructor and no `FromStr`; the only route is
//!    [`CapabilityId::derive`] from a [`ResolvedCapability`]. This is what
//!    makes ownership probe #8 ("constructing a capability from an authored
//!    string") a compile error rather than a runtime check.
//! 2. [`GrantScope`] is a typed lattice, so a downgrade is expressible and
//!    checkable instead of being a string comparison.
//! 3. [`SessionGrant`] is process-local authority with no `Clone`, no
//!    `Display`/`ToString` and a redacted `Debug`. [`AuthorityLease`] is
//!    consumed by the one governed effect entry, so an effect cannot run
//!    twice on one authorization.

use crate::session::SessionId;
use core::fmt;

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
/// This is separate from [`AuthorityLease`]: ordinary effect grants never
/// authorize a compound restore plan. The external checkpoint application
/// owner is the sole project caller of [`Self::issue_at_boundary`]; the
/// workspace architecture gate mechanically rejects any second call site.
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

/// A persisted grant built by the authority from a derived capability.
///
/// Law C5 and amendment §8.2: "Persistent grants are built by the authority
/// from the resolved capability. A model may request a capability but cannot
/// author the stored grant key or widen it."
///
/// Construction is sealed. The earlier `CapabilityGrant::new(capability, scope)`
/// was public, and because `CapabilityId::derive` is public too, *any* caller
/// could resolve a capability of its choosing, wrap it in a grant, and then call
/// `lease()` as often as it liked — no permission decision anywhere in the
/// chain. The only route now is [`CapabilityGrant::from_live`], which reads both
/// coordinates out of an authenticated [`crate::authority::LivePermissionDecision`],
/// so the grant
/// can only describe an effect a principal actually authorized.
///
/// A grant is *persistent* authority and is intentionally reusable by the owner
/// that holds it: `lease` revalidates on every call. `GrantScope::Once` is
/// therefore not representable as a grant at all — see
/// [`AuthorityLease::once_from_live`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityGrant {
    capability: CapabilityId,
    scope: GrantScope,
}

impl CapabilityGrant {
    /// The only route to a persistent grant.
    ///
    /// Takes no independently replaceable coordinate: the capability and the
    /// scope both come from the decision, so a grant can never be assembled
    /// around a capability the answerer never saw, or widened past the scope
    /// they agreed to.
    ///
    /// Refuses `GrantScope::Once`. A once-off authorization is not persistent
    /// authority; letting it become a `CapabilityGrant` is precisely how "Once"
    /// would issue a second lease.
    pub fn from_live(decision: &crate::authority::LivePermissionDecision) -> Option<Self> {
        if matches!(decision.scope(), GrantScope::Once) {
            return None;
        }
        Some(Self {
            capability: decision.capability().clone(),
            scope: decision.scope().clone(),
        })
    }

    pub fn capability(&self) -> &CapabilityId {
        &self.capability
    }

    pub fn scope(&self) -> &GrantScope {
        &self.scope
    }

    /// Whether this grant authorizes `capability` at `requested` scope.
    pub fn authorizes(&self, capability: &CapabilityId, requested: &GrantScope) -> bool {
        &self.capability == capability && self.scope.contains(requested)
    }

    /// The one public route to an [`AuthorityLease`].
    ///
    /// Refuses unless this grant actually authorizes `capability` at
    /// `requested`. There is no other way to obtain a lease, so the governed
    /// effect entry cannot be reached without a grant that covers it.
    pub fn lease(
        &self,
        capability: &CapabilityId,
        requested: GrantScope,
    ) -> Option<AuthorityLease> {
        if !self.authorizes(capability, &requested) {
            return None;
        }
        Some(AuthorityLease::mint(capability.clone(), requested))
    }
}

/// Process-local Session authority produced by `PermissionReply::Session`.
///
/// Deliberate trait omissions (ownership probe #2): no `Clone`, no `Display`,
/// hence no `ToString`, and no serialization route. `Debug` is implemented by
/// hand and is redacted, so diagnostics can name the grant without exporting
/// it. A recorded Session approval is audit truth; it is re-evaluated after
/// process loss and is never reconstructed from a durable row.
pub struct SessionGrant {
    session: SessionId,
    capability: CapabilityId,
}

impl SessionGrant {
    /// The only route to process-local Session authority.
    ///
    /// Both coordinates are read out of the authenticated decision: the
    /// capability from the decision, and the Session from the decision's own
    /// `GrantScope::Session(..)`. Nothing is supplied alongside it.
    ///
    /// That closes two distinct defects in the removed
    /// `PermissionSettlement::session_grant`. It accepted a caller-chosen
    /// `SessionId` that was never compared with the settlement's scope, so a
    /// real approval for one Session could mint authority over another. And it
    /// hung off the durable audit receipt, every input to which is publicly
    /// authorable, so authority could be fabricated from invented data. Neither
    /// shape is expressible now: there is no public constructor for
    /// [`crate::authority::LivePermissionDecision`] at all.
    pub fn from_live(decision: &crate::authority::LivePermissionDecision) -> Option<SessionGrant> {
        if decision.decision() != crate::permission::PermissionReply::Session {
            return None;
        }
        // `mint` already refuses a `Session` reply that is not Session-scoped,
        // so this is coherent by construction rather than by convention.
        let session = decision.session()?;
        Some(Self {
            session: session.clone(),
            capability: decision.capability().clone(),
        })
    }

    pub fn session(&self) -> &SessionId {
        &self.session
    }

    pub fn capability(&self) -> &CapabilityId {
        &self.capability
    }
}

impl fmt::Debug for SessionGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionGrant(<process-local>)")
    }
}

/// A non-clone lease carried through one governed effect.
///
/// Law §8.3: every mutation or external effect crosses one governed entry
/// carrying a non-clone authority lease through effect completion.
/// [`AuthorityLease::consume`] takes `self`, so one authorization cannot run
/// two effects (ownership probe #8, third clause).
#[derive(Debug)]
pub struct AuthorityLease {
    capability: CapabilityId,
    scope: GrantScope,
}

impl AuthorityLease {
    /// Minting is crate-private on purpose.
    ///
    /// The only route from a persistent grant is [`CapabilityGrant::lease`],
    /// which refuses unless the grant actually authorizes the requested
    /// capability at the requested scope. An effect therefore cannot be run
    /// under a lease nobody granted.
    pub(crate) fn mint(capability: CapabilityId, scope: GrantScope) -> Self {
        Self { capability, scope }
    }

    /// The one route for a `Once` authorization.
    ///
    /// Consumes the decision by value, so a single authenticated `Once` answer
    /// yields exactly one lease, and that lease is itself consumed by
    /// [`AuthorityLease::consume`] at the governed effect entry. Two effects
    /// from one "Once" is unrepresentable end to end: the decision cannot be
    /// cloned, it cannot become a reusable [`CapabilityGrant`], and the lease
    /// cannot be cloned either.
    pub fn once_from_live(decision: crate::authority::LivePermissionDecision) -> Option<Self> {
        if !matches!(decision.scope(), GrantScope::Once) {
            return None;
        }
        Some(Self {
            capability: decision.capability().clone(),
            scope: GrantScope::Once,
        })
    }

    pub fn capability(&self) -> &CapabilityId {
        &self.capability
    }

    pub fn scope(&self) -> &GrantScope {
        &self.scope
    }

    /// Consume the lease at the one governed effect entry, yielding the
    /// capability the effect actually ran under.
    pub fn consume(self) -> CapabilityId {
        self.capability
    }
}

#[cfg(test)]
mod tests;
