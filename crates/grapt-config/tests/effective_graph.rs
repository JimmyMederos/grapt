//! R3-e acceptance witnesses for the effective-authority foundation.
//!
//! # Exact executable coverage in this file
//!
//! Seven laws, and only these seven:
//!
//! 1. duplicate and conflicting contributor keys are TYPED rejections, never a
//!    silent last-writer-wins (`duplicate_and_conflicting_keys_are_typed_rejections`);
//! 2. config precedence conflicts are typed and independent of input order
//!    (`config_precedence_conflicts_are_typed_and_order_independent`);
//! 3. a graph with no model contributor is rejected (`a_graph_without_a_model_is_rejected`);
//! 4. illegal empty identities are unrepresentable (`illegal_empty_identities_are_unrepresentable`);
//! 5. a changed environment value is a typed CONFLICT and an unchanged one a
//!    duplicate, so value rotation is observable through the builder
//!    (`a_rotated_environment_value_is_observable_as_a_typed_conflict`);
//! 6. two identity authorities that differ only in key version, or only in key
//!    material, mint different contributions
//!    (`rotating_the_identity_authority_changes_every_contribution_it_touches`);
//! 7. the same value under two authorities is not comparable across them, and
//!    under one authority is stable
//!    (`one_authority_is_content_addressed_and_two_are_not_comparable`).
//!
//! Laws 5-7 are the reachable half of the §8.4 correction. The other half — that
//! no unkeyed secret-derived bytes reach the canonical stream — needs the
//! contributor node rather than a whole snapshot and is witnessed inside the
//! crate, in `contributor::tests`, because the byte surface is deliberately not
//! public. Neither half is the snapshot-level witness, which L2 released into
//! `tests/graph_receipt.rs`.
//!
//! # What this header used to claim
//!
//! It listed eleven laws — receipt content-addressing, per-class semantic
//! change, provenance input-order equivalence, delimiter/collision adversaries,
//! plugin-vs-MCP class separation, config discriminant spoofing, permission
//! authority scope, secret absence, graph immutability, catalog issuance
//! binding, and the tool-visibility query. Twelve scenarios were moved to the
//! pending inventory when `SnapshotBuilder::model` began requiring a
//! registry-issued `ResolvedModelTarget`, and the header was not updated. A test
//! file that advertises coverage it no longer has is worse than one that
//! advertises nothing: a reader checking whether a law is witnessed finds it
//! named here and stops looking.
//!
//! Those laws are no longer absent. L2 MODEL-REGISTRY-ISSUANCE built the
//! issuing owner, so all twelve were restored through the real path and now
//! live in `tests/graph_receipt.rs` and `tests/graph_contributors.rs`, over the
//! shared fixtures in `tests/policy_support.rs`. The pending inventory, its manifest and
//! its validator were removed in the same lane rather than left as an empty
//! claim: a record of nothing deferred is a record that drifts.

use crate::policy_support::{credential, derived_capability, env_name, TestResult};
use grapt_config::policy::{
    AuthorityRealm, ConfigLayer, ConfigSource, ContributionAuthority, CustomSourceName,
    EnvExposure, EnvVarName, KeyVersion, PolicyError, Secret, SnapshotBuilder, ToolName,
};
use grapt_types::{EffectiveGraphId, LayerName, ProviderId, ServiceSlotId};

/// One injected identity authority, declared with a STABLE realm and key
/// version. Every witness that needs two authorities builds the second
/// explicitly, so a test can never be passing because the authority happened to
/// differ.
fn authority(version: &str, key: &[u8]) -> ContributionAuthority {
    let realm = match AuthorityRealm::new("secode-effective-graph") {
        Some(v) => v,
        None => panic!("realm"),
    };
    let version = match KeyVersion::new(version) {
        Some(v) => v,
        None => panic!("key version"),
    };
    ContributionAuthority::new(realm, version, Secret::new(key.to_vec()))
}

#[test]
fn duplicate_and_conflicting_keys_are_typed_rejections() -> TestResult {
    for (record, expected) in [
        (
            "cred-two",
            PolicyError::ConflictingContributor {
                class: "credential",
                key: "anthropic".to_owned(),
            },
        ),
        (
            "cred-one",
            PolicyError::DuplicateContributor {
                class: "credential",
                key: "anthropic".to_owned(),
            },
        ),
    ] {
        let mut builder = SnapshotBuilder::new();
        builder.credential(credential("anthropic", "cred-one", "1"))?;
        let repeated = builder.credential(credential("anthropic", record, "1"));
        assert_eq!(repeated.map(|_| ()), Err(expected));
    }
    Ok(())
}

#[test]
fn config_precedence_conflicts_are_typed_and_order_independent() -> TestResult {
    let authority = authority("v1", b"owner-held");
    let a = ConfigLayer::new(
        &authority,
        5,
        ConfigSource::GlobalFile,
        &Secret::new(b"A".to_vec()),
    );
    let b = ConfigLayer::new(
        &authority,
        5,
        ConfigSource::ProjectFile,
        &Secret::new(b"B".to_vec()),
    );

    for layers in [vec![a.clone(), b.clone()], vec![b, a.clone()]] {
        assert_eq!(
            SnapshotBuilder::new().build(layers).err(),
            Some(PolicyError::PrecedenceConflict { rank: 5 })
        );
    }
    assert_eq!(
        SnapshotBuilder::new().build(vec![a.clone(), a]).err(),
        Some(PolicyError::DuplicateContributor {
            class: "config",
            key: "5".to_owned(),
        })
    );
    Ok(())
}

#[test]
fn a_graph_without_a_model_is_rejected() -> TestResult {
    let builder = SnapshotBuilder::new();
    assert_eq!(
        builder.build(Vec::new()).err(),
        Some(PolicyError::MissingModel)
    );
    Ok(())
}

#[test]
fn illegal_empty_identities_are_unrepresentable() {
    assert!(ToolName::new("").is_none());
    assert!(EnvVarName::new("").is_none());
    assert!(CustomSourceName::new("").is_none());
    assert!(ProviderId::new("").is_none());
    assert!(derived_capability("").is_none());
    assert!(ServiceSlotId::new("").is_none());
    assert!(LayerName::new("").is_none());
    assert!(EffectiveGraphId::new("").is_none());
    assert!(grapt_types::ModelId::new("").is_none());
    assert!(AuthorityRealm::new("").is_none());
    assert!(KeyVersion::new("").is_none());
}

// ---- §8.4: the keyed contribution identity ---------------------------------

#[test]
fn a_rotated_environment_value_is_observable_as_a_typed_conflict() -> TestResult {
    // The reason blanking the field was refused: the graph must still SEE that
    // an environment value changed. With a fixed placeholder both calls below
    // would be duplicates and the rotation would be invisible.
    let authority = authority("v1", b"owner-held");

    let exposure = |value: &[u8]| {
        EnvExposure::new(
            &authority,
            env_name("GRAPT_TOKEN"),
            &Secret::new(value.to_vec()),
        )
    };
    let key = "GRAPT_TOKEN".to_owned();
    let mut builder = SnapshotBuilder::new();
    builder.environment(exposure(b"old-value"))?;
    assert_eq!(
        builder.environment(exposure(b"new-value")).map(|_| ()),
        Err(PolicyError::ConflictingContributor {
            class: "environment",
            key: key.clone()
        })
    );
    assert_eq!(
        builder.environment(exposure(b"old-value")).map(|_| ()),
        Err(PolicyError::DuplicateContributor {
            class: "environment",
            key
        })
    );
    Ok(())
}

#[test]
fn rotating_the_identity_authority_changes_every_contribution_it_touches() {
    let value = Secret::new(b"unchanged-value".to_vec());
    let baseline = authority("v1", b"key-one");

    // A declared version bump, key material held constant…
    let versioned = authority("v2", b"key-one");
    assert_ne!(
        EnvExposure::new(&baseline, env_name("GRAPT_TOKEN"), &value),
        EnvExposure::new(&versioned, env_name("GRAPT_TOKEN"), &value),
        "a declared key-version rotation must change the contribution"
    );

    // …and new key material under an unchanged declared version. Both are
    // required: a mint that ignored the key would pass the first, and one that
    // ignored the version would pass the second.
    let rekeyed = authority("v1", b"key-two");
    assert_ne!(
        EnvExposure::new(&baseline, env_name("GRAPT_TOKEN"), &value),
        EnvExposure::new(&rekeyed, env_name("GRAPT_TOKEN"), &value),
        "new key material must change the contribution even under one version"
    );

    // The same for a config layer, whose oracle was the second half of the
    // finding and is not covered by any assertion above.
    assert_ne!(
        ConfigLayer::new(&baseline, 5, ConfigSource::ProjectFile, &value),
        ConfigLayer::new(&rekeyed, 5, ConfigSource::ProjectFile, &value),
        "a config layer's content identity is keyed too"
    );
}

#[test]
fn one_authority_is_content_addressed_and_two_are_not_comparable() {
    // Content-addressing under ONE stable authority is the property a
    // per-snapshot or random key would have destroyed: two independently
    // resolved graphs over identical authority inputs must agree.
    let authority = authority("v1", b"owner-held");
    let value = Secret::new(b"same-value".to_vec());
    assert_eq!(
        EnvExposure::new(&authority, env_name("GRAPT_TOKEN"), &value),
        EnvExposure::new(&authority, env_name("GRAPT_TOKEN"), &value)
    );

    // A second authority in a different realm shares no identity space, so a
    // contribution cannot be carried between them or compared across them.
    let foreign_realm = match AuthorityRealm::new("some-other-realm") {
        Some(v) => v,
        None => panic!("realm"),
    };
    let foreign_version = match KeyVersion::new("v1") {
        Some(v) => v,
        None => panic!("key version"),
    };
    let foreign = ContributionAuthority::new(
        foreign_realm,
        foreign_version,
        Secret::new(b"owner-held".to_vec()),
    );
    assert_ne!(
        EnvExposure::new(&authority, env_name("GRAPT_TOKEN"), &value),
        EnvExposure::new(&foreign, env_name("GRAPT_TOKEN"), &value)
    );
}
