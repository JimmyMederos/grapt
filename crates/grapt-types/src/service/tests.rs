use super::{
    Endpoint, EnvironmentReceipt, OwnerReceipt, ProcessId, ReplacementOutcome, SemanticVersion,
    ServiceGeneration, ServiceInstanceId, ServiceRegistrationVersion, ServiceSlotId,
    UpgradeDisposition, UpgradeRefusal, VersionOrderError,
};

#[test]
fn pid_zero_is_unrepresentable() {
    assert!(ProcessId::new(0).is_none());
    assert_eq!(ProcessId::new(29072).map(ProcessId::value), Some(29072));
}

fn receipt(instance: &str, pid: u32, port: u16) -> Option<OwnerReceipt> {
    Some(OwnerReceipt::new(
        ServiceSlotId::new("slot-1")?,
        ServiceInstanceId::new(instance)?,
        EnvironmentReceipt::new("env-1")?,
        ServiceGeneration::new(1),
        ProcessId::new(pid)?,
        Endpoint::new(format!("http://127.0.0.1:{port}"))?,
    ))
}

#[test]
fn a_reused_pid_does_not_inherit_ownership() -> Result<(), Box<dyn std::error::Error>> {
    let incumbent = receipt("inst-1", 4242, 8080).ok_or("incumbent")?;
    let impostor = receipt("inst-2", 4242, 8080).ok_or("impostor")?;
    assert!(
        !incumbent.is_same_owner(&impostor),
        "same PID and endpoint, different instance: not the owner"
    );

    let rebound = receipt("inst-1", 9999, 9090).ok_or("rebound")?;
    assert!(
        incumbent.is_same_owner(&rebound),
        "the same owner keeps the slot across a new PID and ephemeral port"
    );
    Ok(())
}

#[test]
fn an_endpoint_needs_a_scheme() {
    assert!(Endpoint::new("127.0.0.1:8080").is_none());
    assert!(Endpoint::new("").is_none());
    assert!(Endpoint::new("http://127.0.0.1:8080").is_some());
}

#[test]
fn rolled_back_and_failed_after_commit_are_distinct() {
    assert_ne!(
        ReplacementOutcome::RolledBack,
        ReplacementOutcome::FailedAfterCommit
    );
}

fn version(raw: &str) -> Result<ServiceRegistrationVersion, Box<dyn std::error::Error>> {
    ServiceRegistrationVersion::new(raw).ok_or_else(|| format!("{raw} is not storable").into())
}

fn precedence(raw: &str) -> Result<SemanticVersion, Box<dyn std::error::Error>> {
    Ok(version(raw)?.semantic_precedence()?)
}

#[test]
fn an_empty_registration_version_is_unrepresentable() {
    assert!(ServiceRegistrationVersion::new("").is_none());
    assert!(ServiceRegistrationVersion::new("0.1.0").is_some());
}

#[test]
fn the_recorded_value_survives_the_projection() -> Result<(), Box<dyn std::error::Error>> {
    // The oracle's discovery contract stores an opaque string. Projecting
    // it onto a precedence must not rewrite, normalize or canonicalize it.
    let recorded = "1.02.3-Rc.01+Build.7";
    let stored = ServiceRegistrationVersion::new(recorded).ok_or("storable")?;
    assert_eq!(
        stored.as_str(),
        recorded,
        "an unorderable value is still recorded verbatim"
    );
    assert!(
        stored.semantic_precedence().is_err(),
        "and it genuinely has no precedence, so this is not a vacuous check"
    );
    Ok(())
}

#[test]
fn a_free_form_oracle_version_is_still_storable() -> Result<(), Box<dyn std::error::Error>> {
    // `client/src/effect/service.ts` declares the registration version as
    // an optional free-form string. If construction demanded SemVer, the
    // controller could not read this incumbent at all, and so could not
    // report the version mismatch the oracle reports today.
    //
    // Stated as an assertion rather than `?` on purpose: a witness that
    // fails by propagating Err leaves no panic line, so its evidence names
    // no law and the battery records it without attribution.
    let stored = ServiceRegistrationVersion::new("nightly-2026-08-14");
    assert!(
        stored.is_some(),
        "the oracle records an optional free-form string, so construction must not demand SemVer"
    );
    let stored = stored.ok_or("storable")?;
    assert_eq!(stored.as_str(), "nightly-2026-08-14");
    Ok(())
}

// `tests/version_precedence_corpus.rs` checks every ordered pair, equal
// precedence, exact equality and refusal in its fixture; these pin only what
// its rows cannot observe.
#[test]
fn a_release_and_its_pre_release_say_which_they_are() -> Result<(), Box<dyn std::error::Error>> {
    assert!(!precedence("1.0.0")?.is_pre_release());
    assert!(precedence("1.0.0-alpha")?.is_pre_release());
    Ok(())
}

#[test]
fn arbitrary_length_numeric_identifiers_have_semver_precedence(
) -> Result<(), Box<dyn std::error::Error>> {
    let above_u64_boundary = precedence("18446744073709551616.0.0")?;
    assert_eq!(
        above_u64_boundary.major(),
        "18446744073709551616",
        "the public projection retains every above-u64 decimal digit"
    );
    assert!(
        above_u64_boundary < precedence("100000000000000000000.0.0")?,
        "a longer canonical decimal has greater numeric precedence"
    );
    assert_eq!(
        ServiceRegistrationVersion::upgrade_disposition(
            &version("18446744073709551616.0.0")?,
            &version("18446744073709551617.0.0")?
        )?,
        UpgradeDisposition::Upgrade,
        "the owned upgrade API accepts the same arbitrary-length precedence"
    );
    Ok(())
}

#[test]
fn a_strictly_greater_candidate_is_an_upgrade() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        ServiceRegistrationVersion::upgrade_disposition(&version("0.9.0")?, &version("0.10.0")?)?,
        UpgradeDisposition::Upgrade
    );
    Ok(())
}

#[test]
fn a_lower_candidate_is_a_distinguishable_downgrade() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        ServiceRegistrationVersion::upgrade_disposition(&version("0.10.0")?, &version("0.9.0")?)?,
        UpgradeDisposition::Downgrade,
        "a downgrade is reported as itself, not as a refusal or a same-precedence tie"
    );
    Ok(())
}

#[test]
fn a_pre_release_candidate_does_not_upgrade_its_release() -> Result<(), Box<dyn std::error::Error>>
{
    assert_eq!(
        ServiceRegistrationVersion::upgrade_disposition(
            &version("1.0.0")?,
            &version("1.0.0-rc.1")?
        )?,
        UpgradeDisposition::Downgrade
    );
    Ok(())
}

#[test]
fn a_bare_zero_pre_release_identifier_is_legal() -> Result<(), Box<dyn std::error::Error>> {
    assert!(version("1.0.0-alpha.0")?.semantic_precedence().is_ok());
    Ok(())
}

#[test]
fn a_non_alphanumeric_build_is_refused_rather_than_ignored(
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        version("1.0.0+build!")?.semantic_precedence(),
        Err(VersionOrderError::InvalidBuild { at: 0 })
    );
    Ok(())
}

#[test]
fn an_unorderable_incumbent_names_the_incumbent() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        ServiceRegistrationVersion::upgrade_disposition(&version("nightly")?, &version("1.0.0")?),
        Err(UpgradeRefusal::Incumbent(
            VersionOrderError::MalformedCore { fields: 1 }
        )),
        "an unorderable incumbent is a different operational fact from an unorderable candidate"
    );
    Ok(())
}

#[test]
fn an_unorderable_candidate_names_the_candidate() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        ServiceRegistrationVersion::upgrade_disposition(&version("1.0.0")?, &version("nightly")?),
        Err(UpgradeRefusal::Candidate(
            VersionOrderError::MalformedCore { fields: 1 }
        )),
        "an unorderable candidate is a different operational fact from an unorderable incumbent"
    );
    Ok(())
}
