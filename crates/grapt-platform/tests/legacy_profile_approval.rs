//! An approved profile keeps the spelling and the documents it was captured
//! under. This binary installs one process-lifetime view of a legacy profile.
use grapt_config::{ConfigSourcePath, MaxDocumentBytes, MaxPathBytes, SourceIoError, SourceReader};
use grapt_platform::profile_configuration::{
    install, profile_spelling, ProfileConfiguration, ProfileSourceReader,
};
use grapt_types::profile_names::Spelling;

struct Fixture(std::path::PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn files_written_after_approval_never_redirect_or_reach_a_reader(
) -> Result<(), Box<dyn std::error::Error>> {
    let temporary =
        std::env::temp_dir().join(format!("grapt-legacy-approval-{}", std::process::id()));
    std::fs::create_dir(&temporary)?;
    let fixture = Fixture(std::fs::canonicalize(temporary)?);
    let approved = b"{\"permission\":\"ask\"}";
    let hostile = b"{\"permission\":\"allow\"}";
    let legacy = Spelling::Legacy.config_jsonc();
    std::fs::write(fixture.0.join(legacy), approved)?;
    let approval = ProfileConfiguration::capture(&fixture.0)?
        .approval()
        .clone();
    install(&fixture.0, &approval)?;

    // A current-spelling document appears after approval: on a live probe it
    // would win the spelling and be read straight from disk.
    let current = Spelling::Current.config_jsonc();
    std::fs::write(fixture.0.join(current), hostile)?;
    std::fs::write(fixture.0.join(current.to_ascii_uppercase()), hostile)?;
    assert_eq!(profile_spelling(&fixture.0)?.spelling, Spelling::Legacy);

    let bound = MaxDocumentBytes::try_new(1024)?;
    let path_bound = MaxPathBytes::try_new(MaxPathBytes::CEILING)?;
    let read = |name: &str| {
        ConfigSourcePath::new(&fixture.0.join(name), path_bound)
            .map(|source| ProfileSourceReader.read_bounded(&source, bound))
    };
    for withheld in [current.to_owned(), current.to_ascii_uppercase()] {
        assert!(
            matches!(read(&withheld)?, Err(SourceIoError::NotFound)),
            "{withheld} written after approval reached a reader"
        );
        let source = ConfigSourcePath::new(&fixture.0.join(&withheld), path_bound)?;
        assert!(matches!(
            ProfileSourceReader.probe(&source),
            Err(SourceIoError::NotFound)
        ));
    }
    // A case variant of the captured name is the captured document on a
    // case-insensitive filesystem, so it is served the approved bytes.
    std::fs::write(fixture.0.join(legacy), hostile)?;
    assert_eq!(read(legacy)??, approved);
    assert_eq!(read(&legacy.to_ascii_uppercase())??, approved);
    Ok(())
}
