//! `PublishedConfig::load` keeps the typed cause of every storage and reload
//! refusal reachable through [`std::error::Error::source`], while its own
//! diagnostic text stays redacted.

use super::{ConfigPublicationError, PublishedConfig};
use crate::scratch_root::ScratchRoot;
use grapt_config::ReloadRefusal;

/// A marker that must never surface: a malformed document's content stays out
/// of every rendered diagnostic.
const SECRET_MARKER: &str = "sk-witness-content-must-never-be-echoed";

/// A configuration document that loads fully, so publication proceeds past
/// the session and into the connection storage read.
const PUBLISHED_DOCUMENT: &str = r#"{
  "store":{"authority":"open-ready"},
  "product":{"build":"publication-cause-witness"},
  "provider":{
    "id":"openai","model":"gpt-5.6","base_model":"gpt-5.6",
    "family":"gpt-5","route":"responses","account":"account-a",
    "credential_version":"credential-v1","policy_version":"df0-policy-v1",
    "variants":[]
  }
}"#;

/// Walk `error`'s source chain for the first cause of type `T`.
fn cause<'a, T: std::error::Error + 'static>(
    error: &'a (dyn std::error::Error + 'static),
) -> &'a T {
    let mut source = Some(error);
    while let Some(current) = source {
        if let Some(found) = current.downcast_ref::<T>() {
            return found;
        }
        source = current.source();
    }
    panic!("the source chain lost its typed cause");
}

#[test]
fn a_malformed_document_keeps_its_reload_refusal_and_redacted_text() -> std::io::Result<()> {
    let scratch = ScratchRoot::new("publication-malformed")?;
    std::fs::write(
        scratch.path().join("grapt.jsonc"),
        format!(r#"{{"provider":{{"credential":"{SECRET_MARKER}"}}}} not jsonc"#),
    )?;
    let error = match PublishedConfig::load(scratch.path()) {
        Err(error) => error,
        Ok(_) => panic!("a malformed document was published"),
    };
    assert!(matches!(error, ConfigPublicationError::Load(_)));
    let refusal = cause::<ReloadRefusal>(&error);
    assert!(matches!(refusal, ReloadRefusal::Incomplete(_)));
    // The diagnostic is exactly the prefix plus the refusal's own rendering —
    // the text a rendered string carried before, with the cause kept typed.
    assert_eq!(
        error.to_string(),
        format!("platform configuration could not be loaded: {refusal}")
    );
    assert!(
        !error.to_string().contains(SECRET_MARKER),
        "the diagnostic echoed document content"
    );
    Ok(())
}

#[test]
fn unreadable_connection_storage_keeps_its_io_cause_and_redacted_text() -> std::io::Result<()> {
    let scratch = ScratchRoot::new("publication-storage")?;
    std::fs::write(scratch.path().join("grapt.jsonc"), PUBLISHED_DOCUMENT)?;
    // A directory where the owner-only connections document must be: the
    // storage read refuses before any document byte can be quoted.
    std::fs::create_dir(scratch.path().join(grapt_connections::store::FILE))?;
    let error = match PublishedConfig::load(scratch.path()) {
        Err(error) => error,
        Ok(_) => panic!("unreadable connection storage was published"),
    };
    assert!(matches!(error, ConfigPublicationError::Load(_)));
    let storage = cause::<std::io::Error>(&error);
    // The diagnostic names only the error kind: neither the OS message nor
    // the profile path reaches the rendered text.
    assert_eq!(
        error.to_string(),
        format!(
            "platform configuration could not be loaded: connection storage refused: {:?}",
            storage.kind()
        )
    );
    assert!(
        !error.to_string().contains(&storage.to_string()),
        "the diagnostic echoed the OS message"
    );
    assert!(
        !error
            .to_string()
            .contains(&scratch.path().display().to_string()),
        "the diagnostic echoed the profile path"
    );
    Ok(())
}
