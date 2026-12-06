//! Authority principals, decision sources, the permission settlement receipt
//! and the injected clock/ID seams.
//!
//! Permission settlements record durable audit facts. Clock and ID authorities
//! provide deterministic inputs to the components that create those facts.

mod audit;
mod determinism;

pub use crate::policy_version::PolicyVersion;
pub use audit::{
    AuthorityPrincipal, AuthoritySource, DenialProvenance, LayerName, PermissionSettlement,
    PermissionSettlementParts, PermissionSettlementRecord,
};
pub use determinism::{ClockAuthority, DeterministicAuthorities, IdAuthority, IdToken, Timestamp};

#[cfg(test)]
pub(crate) use determinism::{FixedClock, FixedIds};

#[cfg(test)]
mod tests;
