use super::determinism::{CountingIds, FixedClock};
use super::{
    AuthorityPrincipal, AuthoritySource, DenialProvenance, DeterministicAuthorities, IdToken,
    LayerName, PermissionSettlement, PermissionSettlementParts, PermissionSettlementRecord,
    PolicyVersion, Timestamp,
};
use crate::capability::{CapabilityId, GrantScope, RealizedEnforcement};
use crate::capability::{EffectClass, EgressAuthority, FilesystemAuthority, ResolvedCapability};
use crate::credential::AccountId;
use crate::model::AgentId;
use crate::permission::PermissionReply;
use crate::subagent::EffectiveGraphId;
use crate::transport::{AuthenticatedClientId, DecisionNonce, RequestId};

fn capability() -> CapabilityId {
    CapabilityId::derive(&ResolvedCapability::new(
        EffectClass::FilesystemRead,
        None,
        FilesystemAuthority::default(),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    ))
}

fn parts(
    decision: PermissionReply,
) -> Result<PermissionSettlementParts, Box<dyn std::error::Error>> {
    Ok(PermissionSettlementParts {
        permission: "per_1".parse()?,
        decision,
        principal: AuthorityPrincipal::Human {
            account: AccountId::new("acct-1").ok_or("account")?,
        },
        source: AuthoritySource::DirectReply,
        capability: capability(),
        scope: GrantScope::Once,
        policy: PolicyVersion::new("policy-1").ok_or("policy")?,
        effective_graph: EffectiveGraphId::new("graph-1").ok_or("graph")?,
        enforcement: RealizedEnforcement::HarnessOnly,
        denial: None,
        client: AuthenticatedClientId::new("client-1").ok_or("client")?,
        request: RequestId::new("req-1").ok_or("request")?,
        nonce: DecisionNonce::new("nonce-1").ok_or("nonce")?,
    })
}

#[test]
fn refusal_without_provenance_is_unbuildable() -> Result<(), Box<dyn std::error::Error>> {
    let mut refused = parts(PermissionReply::Reject)?;
    refused.denial = None;
    assert!(
        PermissionSettlement::new(refused).is_none(),
        "a denial must say where the refusal came from"
    );
    Ok(())
}

#[test]
fn grant_carrying_denial_provenance_is_unbuildable() -> Result<(), Box<dyn std::error::Error>> {
    let mut granted = parts(PermissionReply::Once)?;
    granted.denial = Some(DenialProvenance::ReportedByPrincipal);
    assert!(PermissionSettlement::new(granted).is_none());
    Ok(())
}

#[test]
fn well_formed_grant_and_refusal_both_build() -> Result<(), Box<dyn std::error::Error>> {
    assert!(PermissionSettlement::new(parts(PermissionReply::Once)?).is_some());

    let mut refused = parts(PermissionReply::Reject)?;
    refused.denial = Some(DenialProvenance::ReportedByPrincipal);
    assert!(PermissionSettlement::new(refused).is_some());
    Ok(())
}

#[test]
fn exact_duplicate_reconciles_and_a_conflict_does_not() -> Result<(), Box<dyn std::error::Error>> {
    let first =
        PermissionSettlement::new(parts(PermissionReply::Once)?).ok_or("first settlement")?;
    let duplicate = PermissionSettlement::new(parts(PermissionReply::Once)?).ok_or("duplicate")?;
    assert!(first.reconciles_with(&duplicate));

    let conflicting = PermissionSettlement::new(parts(PermissionReply::Session)?)
        .ok_or("conflicting settlement")?;
    assert!(
        !first.reconciles_with(&conflicting),
        "a different decision under the same tuple must refuse, not reconcile"
    );
    Ok(())
}

#[test]
fn a_stored_settlement_records_attribution_and_never_live_authority(
) -> Result<(), Box<dyn std::error::Error>> {
    let legacy = PermissionSettlementRecord::LegacyUnattributed {
        permission: "per_legacy".parse()?,
        decision: PermissionReply::Always,
    };
    assert!(
        legacy.attributed_settlement().is_none(),
        "an unattributed v1 receipt is audit truth only"
    );

    let attributed = PermissionSettlementRecord::Attributed(Box::new(
        PermissionSettlement::new(parts(PermissionReply::Once)?).ok_or("settlement")?,
    ));
    assert!(attributed.attributed_settlement().is_some());
    Ok(())
}

#[test]
fn default_policy_is_not_a_layer_name() -> Result<(), Box<dyn std::error::Error>> {
    let fallback = AuthoritySource::DefaultPolicy {
        policy: PolicyVersion::new("policy-1").ok_or("policy")?,
    };
    let layer = AuthoritySource::PolicyLayer {
        layer: LayerName::new("policy-1").ok_or("layer")?,
    };
    assert_ne!(
        fallback, layer,
        "a default-policy decision must not be readable as a configured layer"
    );
    Ok(())
}

#[test]
fn a_model_reviewer_is_not_a_human() -> Result<(), Box<dyn std::error::Error>> {
    let reviewer = AuthorityPrincipal::AutomatedReviewer {
        agent: AgentId::new("agent-1").ok_or("agent")?,
    };
    assert!(!reviewer.is_human());
    assert!(AuthorityPrincipal::Human {
        account: AccountId::new("acct-1").ok_or("account")?,
    }
    .is_human());
    Ok(())
}

#[test]
fn id_token_is_inert() -> Result<(), Box<dyn std::error::Error>> {
    // A caller can build a token. That is deliberate: external adapters
    // implement IdAuthority. What must NOT exist is a route from this
    // value into durable or live authority.
    let forged = IdToken::new("forged").ok_or("token")?;
    assert_eq!(forged.as_str(), "forged");

    assert!(IdToken::new("").is_none());
    Ok(())
}

#[test]
fn injected_authorities_are_deterministic() -> Result<(), Box<dyn std::error::Error>> {
    let clock = FixedClock(1_700_000_000_000);
    let ids = CountingIds::default();
    let authorities = DeterministicAuthorities::new(&clock, &ids);

    assert_eq!(authorities.now(), Timestamp::from_millis(1_700_000_000_000));
    assert_eq!(authorities.now(), Timestamp::from_millis(1_700_000_000_000));
    assert_eq!(authorities.mint().as_str(), "id-1");
    assert_eq!(authorities.mint().as_str(), "id-2");
    Ok(())
}
