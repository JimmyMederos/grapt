//! Native search is an explicit user-owned provider-network choice. Repository
//! configuration can narrow that choice; it can never turn network access on.
use grapt_extensions::{refusal_text, user_owned, CatalogError, CatalogSources};
use grapt_provider::{WebSearchAccess, WebSearchSpec};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub(crate) enum WebSearchConfigError {
    #[error("{0}")]
    Discover(#[from] CatalogError),
    #[error("{}", refusal_text("web_search must be a string", Path::new(path)))]
    NotString { path: String },
    #[error(
        "{}",
        refusal_text("web_search must be disabled, cached, or live", Path::new(path))
    )]
    InvalidMode { path: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Mode {
    Disabled,
    Cached,
    Live,
}
impl Mode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "disabled" => Some(Self::Disabled),
            "cached" => Some(Self::Cached),
            "live" => Some(Self::Live),
            _ => None,
        }
    }
    fn spec(self) -> Option<WebSearchSpec> {
        match self {
            Self::Disabled => None,
            Self::Cached => Some(WebSearchSpec::new(WebSearchAccess::Cached)),
            Self::Live => Some(WebSearchSpec::new(WebSearchAccess::Live)),
        }
    }
}
pub(crate) fn read(
    service_root: &Path,
    directory: &Path,
) -> Result<Option<WebSearchSpec>, WebSearchConfigError> {
    resolve(&CatalogSources::discover(service_root, directory)?)
}
fn resolve(sources: &CatalogSources) -> Result<Option<WebSearchSpec>, WebSearchConfigError> {
    let mut selected = Mode::Disabled;
    let mut ceiling = Mode::Live;
    for document in &sources.documents {
        let Some(value) = document.value.get("web_search") else {
            continue;
        };
        let raw = value
            .value()
            .as_str()
            .ok_or_else(|| WebSearchConfigError::NotString {
                path: document.source.clone(),
            })?;
        let mode = Mode::parse(raw).ok_or_else(|| WebSearchConfigError::InvalidMode {
            path: document.source.clone(),
        })?;
        if user_owned(document.origin) {
            selected = mode;
        } else {
            ceiling = ceiling.min(mode);
        }
    }
    Ok(selected.min(ceiling).spec())
}
#[cfg(test)]
mod tests {
    use super::*;
    use grapt_extensions::CatalogEnvironment;
    type TestResult = Result<(), Box<dyn std::error::Error>>;
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn repository_settings_cannot_enable_or_widen_user_owned_search() -> TestResult {
        let root = Scratch(std::env::temp_dir().join(format!(
            "grapt-native-search-{}",
            grapt_store::OsRandomIds::seed()?.instance()
        )));
        let profile = root.0.join("service");
        let repo = root.0.join("repo");
        std::fs::create_dir_all(&profile)?;
        std::fs::create_dir_all(&repo)?;
        let read = || {
            CatalogSources::read(&repo, CatalogEnvironment::isolated(&root.0))
                .map_err(WebSearchConfigError::Discover)
                .and_then(|sources| resolve(&sources))
        };
        std::fs::write(repo.join("grapt.json"), r#"{"web_search":"live"}"#)?;
        assert!(read()?.is_none());
        std::fs::write(profile.join("grapt.json"), r#"{"web_search":"cached"}"#)?;
        assert_eq!(read()?.map(|s| s.access()), Some(WebSearchAccess::Cached));
        std::fs::write(profile.join("grapt.json"), r#"{"web_search":"live"}"#)?;
        std::fs::write(repo.join("grapt.json"), r#"{"web_search":"cached"}"#)?;
        assert_eq!(read()?.map(|s| s.access()), Some(WebSearchAccess::Cached));
        std::fs::write(repo.join("grapt.json"), r#"{"web_search":"disabled"}"#)?;
        assert!(read()?.is_none());
        std::fs::write(repo.join("grapt.json"), r#"{"web_search":true}"#)?;
        assert!(read().is_err());
        Ok(())
    }
}
