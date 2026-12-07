use super::{
    CapabilityId, EffectClass, EgressAuthority, FilesystemAuthority, GrantScope,
    RealizedEnforcement, ResolvedCapability,
};
use crate::location::ProjectId;
use crate::path::PathIdentity;
use crate::session::SessionId;

fn path(raw: &str) -> PathIdentity {
    PathIdentity::canonical(raw)
}

fn read_capability(root: &str) -> ResolvedCapability {
    ResolvedCapability::new(
        EffectClass::FilesystemRead,
        None,
        FilesystemAuthority::new(vec![path(root)], Vec::new(), Vec::new()),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    )
}

#[test]
fn identity_is_derived_from_coordinates_not_authored() {
    let a = CapabilityId::derive(&read_capability("/work"));
    let b = CapabilityId::derive(&read_capability("/work"));
    assert_eq!(a, b, "same coordinates must derive one identity");

    let other = CapabilityId::derive(&read_capability("/etc"));
    assert_ne!(a, other, "a different root is a different capability");
}

#[test]
fn root_ordering_does_not_change_identity() {
    let ordered = FilesystemAuthority::new(vec![path("/a"), path("/b")], Vec::new(), Vec::new());
    let reversed = FilesystemAuthority::new(vec![path("/b"), path("/a")], Vec::new(), Vec::new());
    assert_eq!(ordered, reversed);
}

#[test]
fn realized_enforcement_is_part_of_identity() {
    let harness = read_capability("/work");
    let sandboxed = ResolvedCapability::new(
        EffectClass::FilesystemRead,
        None,
        FilesystemAuthority::new(vec![path("/work")], Vec::new(), Vec::new()),
        EgressAuthority::default(),
        RealizedEnforcement::PlatformSandbox {
            backend: "seatbelt".into(),
        },
    );
    assert_ne!(
        CapabilityId::derive(&harness),
        CapabilityId::derive(&sandboxed),
        "same coordinates under different enforcement are different authority"
    );
}

#[test]
fn separator_injection_cannot_forge_another_identity() {
    // A path containing the canonical separators must not encode to the
    // same form as two genuinely distinct roots.
    let forged = FilesystemAuthority::new(vec![path("/a,/b")], Vec::new(), Vec::new());
    let genuine = FilesystemAuthority::new(vec![path("/a"), path("/b")], Vec::new(), Vec::new());
    let forged = ResolvedCapability::new(
        EffectClass::FilesystemRead,
        None,
        forged,
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    let genuine = ResolvedCapability::new(
        EffectClass::FilesystemRead,
        None,
        genuine,
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    assert_ne!(
        CapabilityId::derive(&forged),
        CapabilityId::derive(&genuine)
    );
}

#[test]
fn scope_lattice_refuses_cross_dimension_widening() -> Result<(), Box<dyn std::error::Error>> {
    let session = "ses_a".parse::<SessionId>()?;
    let other = "ses_b".parse::<SessionId>()?;
    let held = GrantScope::Session(session.clone());

    assert!(held.contains(&GrantScope::Once));
    assert!(held.contains(&GrantScope::Attempt));
    assert!(held.contains(&GrantScope::Session(session)));
    assert!(
        !held.contains(&GrantScope::Session(other)),
        "another Session is not covered"
    );
    assert!(
        !held.contains(&GrantScope::Project(
            ProjectId::new("proj").ok_or("project id")?
        )),
        "a Session grant never widens to a Project"
    );
    Ok(())
}

#[test]
fn narrow_scope_never_covers_a_wider_request() -> Result<(), Box<dyn std::error::Error>> {
    let once = GrantScope::Once;
    assert!(once.contains(&GrantScope::Once));
    assert!(!once.contains(&GrantScope::Attempt));
    assert!(!once.contains(&GrantScope::Session("ses_a".parse::<SessionId>()?)));
    assert!(once.rank() < GrantScope::Attempt.rank());
    Ok(())
}

// ---------------------------------------------------------------------
// L1 MODEL-TARGET-CAPABILITY-IDENTITY
//
// THREE canonical forms are minted in this crate, not two. Effect classes
// derive through `CapabilityId::derive`; `checkpoint::restore_plan` derives
// a `restore-plan|` form into `CheckpointRestoreCapabilityId`; and
// `model::ResolvedModelTarget::resolve` derives a `model-target|` form into
// the separate `ModelTargetCapabilityId`.
//
// The nominal split stops every form being COMPARED with either of the other
// two. It does not by itself stop the three ENCODINGS from colliding. Until
// this witness the union was injective only by the accident that no
// `EffectClass` literal happens to spell `model-target` or `restore-plan`,
// which was stated nowhere and enforced by nothing.
//
// So the witness is three-way and reads the real bytes each of the three
// producers emits. It never restates a literal from the source it checks.
// ---------------------------------------------------------------------

/// The namespace an `EffectClass` canonical form must open with.
///
/// This is the ONE source of truth for effect namespaces in this witness, and
/// it has NO wildcard arm on purpose. Adding an `EffectClass` variant stops this
/// file COMPILING until the new variant names its namespace here — which is the
/// same review pressure the enum's own note describes, applied to the witness
/// that checks it.
///
/// The shape this replaces was circular (cold review, G1). Two
/// hand-authored five-element lists lived in this file and were compared with
/// `assert_eq!(effects.len(), EFFECT_PREFIXES.len())`, under a message claiming
/// every variant was covered. Nothing tied either list to the enum, so a sixth
/// variant left both at five, the assertion passed, and the new namespace was
/// never compared against `model-target|` or `restore-plan|` — precisely the
/// outcome the message promised to prevent. An "exactly N" bound asserted
/// against a second hand-written N proves nothing about the enum.
///
/// It matters here rather than being cosmetic: this witness is what the
/// residuals record nominates. It is also unreachable by a mutation row,
/// because adding an enum variant is not a mutation of existing source, so no
/// `MC` row could have caught the gap.
fn effect_prefix(class: EffectClass) -> &'static str {
    match class {
        EffectClass::FilesystemRead => "fs.read|",
        EffectClass::FilesystemWrite => "fs.write|",
        EffectClass::ProcessSpawn => "proc.spawn|",
        EffectClass::NetworkEgress => "net.egress|",
        EffectClass::ToolInvoke => "tool.invoke|",
    }
}

/// Every closed `EffectClass` variant, paired with the real canonical form it
/// derives and the namespace [`effect_prefix`] says that form must open with.
///
/// Both halves come from `effect_prefix`, so the forms under test and the
/// prefixes they are checked against cannot drift apart.
fn every_effect_form() -> Vec<(&'static str, String)> {
    [
        EffectClass::FilesystemRead,
        EffectClass::FilesystemWrite,
        EffectClass::ProcessSpawn,
        EffectClass::NetworkEgress,
        EffectClass::ToolInvoke,
    ]
    .into_iter()
    .map(|class| {
        let form = CapabilityId::derive(&ResolvedCapability::new(
            class,
            None,
            FilesystemAuthority::new(vec![path("/work")], Vec::new(), Vec::new()),
            EgressAuthority::default(),
            RealizedEnforcement::HarnessOnly,
        ))
        .as_str()
        .to_owned();
        (effect_prefix(class), form)
    })
    .collect()
}

fn model_target_form() -> Option<String> {
    use crate::authority::PolicyVersion;
    use crate::credential::{AccountId, CredentialVersion};
    use crate::model::test_catalog::{catalog, model_ref};
    use crate::model::{ModelRouteId, ResolvedModelTarget};

    let catalog = catalog("cat-1", &[("anthropic", "claude", "claude-opus-5")])?;
    let target = ResolvedModelTarget::resolve(
        model_ref(&catalog, "anthropic", "claude-opus-5")?,
        ModelRouteId::new("rt_1")?,
        AccountId::new("acct_1")?,
        CredentialVersion::new("3")?,
        PolicyVersion::new("pol_1")?,
    );
    Some(target.capability().as_str().to_owned())
}

#[test]
fn the_three_canonical_namespaces_are_pairwise_disjoint() -> Result<(), Box<dyn std::error::Error>>
{
    let plan = crate::checkpoint::tests::support::settled_plan().ok_or("settled restore plan")?;
    let mut forms = every_effect_form();
    forms.push((
        "restore-plan|",
        plan.required_capability().as_str().to_owned(),
    ));
    forms.push((
        "model-target|",
        model_target_form().ok_or("resolved model target")?,
    ));

    for (index, (expected, form)) in forms.iter().enumerate() {
        assert!(form.starts_with(expected), "expected namespace {expected}");
        for (other_index, (other, _)) in forms.iter().enumerate() {
            if index != other_index {
                assert!(!form.starts_with(other), "{expected} overlaps {other}");
            }
        }
    }
    Ok(())
}
