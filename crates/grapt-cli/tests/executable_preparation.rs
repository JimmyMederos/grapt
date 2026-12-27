//! Preparation must fail honestly before a timed child/HTTP operation begins.
#![forbid(unsafe_code)]

#[path = "../../../test-support/executable.rs"]
mod executable;

use crate::tmp_guard::Dir;
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn executable_preparation_reads_through_the_last_partial_page() -> TestResult {
    let root = Dir::new("executable-preparation")?;
    let path = root.join("fixture-program");
    let bytes = vec![7; 2 * 64 * 1024 + 37];
    std::fs::write(&path, &bytes)?;
    assert_eq!(executable::prepare(&path)?, bytes.len() as u64);
    assert_eq!(
        std::fs::read(&path)?,
        bytes,
        "preparation changed the program"
    );
    Ok(())
}

#[test]
fn missing_executable_is_a_named_preparation_failure() -> TestResult {
    let root = Dir::new("executable-preparation")?;
    let failure = executable::prepare(&root.join("absent"));
    assert!(failure.is_err(), "missing evidence passed preparation");
    assert!(failure
        .err()
        .is_some_and(|message| message.contains("executable preparation")));
    Ok(())
}

#[test]
fn empty_and_non_regular_executables_are_not_prepared() -> TestResult {
    let root = Dir::new("executable-preparation")?;
    let path = root.join("empty");
    std::fs::write(&path, [])?;
    assert!(executable::prepare(&path).is_err());
    assert!(executable::prepare(root.as_path()).is_err());
    Ok(())
}

#[test]
fn an_oversize_executable_fails_before_reading_its_contents() -> TestResult {
    let root = Dir::new("executable-preparation")?;
    let path = root.join("oversize");
    let file = std::fs::File::create(&path)?;
    file.set_len(executable::MAX_EXECUTABLE_BYTES + 1)?;
    let failure = executable::prepare(&path);
    assert!(failure.is_err());
    assert!(failure
        .err()
        .is_some_and(|message| message.contains("bound")));
    Ok(())
}
