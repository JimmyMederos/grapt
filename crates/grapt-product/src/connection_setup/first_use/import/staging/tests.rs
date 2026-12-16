use super::super::tests::Scratch;
use super::*;

#[test]
fn ir_nonempty_profile_created_before_publish_is_preserved() -> Result<(), String> {
    let scratch = Scratch::new("stranger-at-publish")?;
    let target = scratch.0.join("profile");
    let result = initialize(&target, |root| {
        fs::write(root.join("ready"), b"IR_STAGED").map_err(|error| error.to_string())?;
        fs::create_dir(&target).map_err(|error| error.to_string())?;
        fs::write(target.join("keep"), b"IR_USER_DATA").map_err(|error| error.to_string())
    });
    assert!(result.is_err());
    assert_eq!(
        fs::read_dir(&scratch.0)
            .map_err(|error| error.to_string())?
            .count(),
        1
    );
    assert_eq!(
        fs::read(target.join("keep")).map_err(|error| error.to_string())?,
        b"IR_USER_DATA"
    );
    Ok(())
}

#[test]
fn ir_markerless_half_profile_is_untouched_and_has_move_aside_advice() -> Result<(), String> {
    let scratch = Scratch::new("markerless")?;
    let source = scratch.account()?;
    let target = scratch.0.join("profile");
    fs::create_dir(&target).map_err(|error| error.to_string())?;
    fs::write(target.join("grapt.jsonc"), b"IR_TORN_CONFIG").map_err(|error| error.to_string())?;
    let error = super::super::initialize(&target, &source)
        .err()
        .ok_or("IR markerless half-profile accepted")?
        .to_string();
    assert!(
        error.contains("move it aside")
            && error.contains("rerun")
            && error.contains(&target.display().to_string()),
        "IR unsafe or unhelpful recovery: {error}"
    );
    assert_eq!(
        fs::read(target.join("grapt.jsonc")).map_err(|error| error.to_string())?,
        b"IR_TORN_CONFIG"
    );
    Ok(())
}

#[test]
fn ir_refused_destination_preserves_an_unclaimed_generation() -> Result<(), String> {
    let scratch = Scratch::new("unclaimed-generation")?;
    let target = scratch.0.join("profile");
    let staged = StagedProfile::begin(&target).map_err(|error| error.to_string())?;
    let owned = staged.root.clone();
    fs::create_dir(&owned).map_err(|error| error.to_string())?;
    fs::write(owned.join("keep"), b"IR_UNCLAIMED").map_err(|error| error.to_string())?;
    drop(staged);
    fs::create_dir(&target).map_err(|error| error.to_string())?;
    let refusal = initialize(&target, |_| Err(std::io::Error::other("provisioning ran")));
    let error = refusal.err().ok_or("staging accepted an existing target")?;
    assert!(
        matches!(&error, InitializeStageError::Stage(StageError::AlreadyExists(path)) if path == &target)
    );
    assert_eq!(error.to_string(), format!("profile {} already exists; choose an unused profile directory; if setup was interrupted, move it aside, then rerun setup", target.display()));
    assert_eq!(
        fs::read(owned.join("keep")).map_err(|error| error.to_string())?,
        b"IR_UNCLAIMED"
    );
    Ok(())
}

#[test]
fn missing_profile_parent_retains_the_filesystem_error() -> Result<(), std::io::Error> {
    use std::error::Error;

    let scratch = tempfile::tempdir()?;
    let target = scratch.path().join("missing").join("profile");
    let Err(error) = initialize(&target, |_| Ok::<_, std::io::Error>(())) else {
        panic!("staging accepted a missing parent");
    };
    assert!(matches!(
        error,
        InitializeStageError::Stage(StageError::Parent(_))
    ));
    assert_eq!(error.to_string(), "profile parent cannot be resolved");
    let source = error
        .source()
        .and_then(Error::source)
        .and_then(|cause| cause.downcast_ref::<std::io::Error>());
    assert_eq!(
        source.map(std::io::Error::kind),
        Some(std::io::ErrorKind::NotFound)
    );
    assert!(!target.exists());
    Ok(())
}
