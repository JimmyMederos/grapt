//! Why a configuration catalog cannot be read or trusted. Each variant is one
//! refusal, worded as the user is shown it; a refusal tied to one document
//! names that document after its reason.

use std::io::ErrorKind;
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CatalogError {
    /// `reason`, then the document it refused: "<reason>: <directories>/<file>".
    #[error("{}", super::refusal_text(&.reason.to_string(), .path))]
    Document {
        reason: Box<CatalogError>,
        path: PathBuf,
    },
    #[error("catalog home directory is not configured")]
    HomeUnset,
    #[error("catalog environment {name} exceeds its bound")]
    EnvironmentBound { name: String },
    #[error("catalog environment {name} is not UTF-8")]
    EnvironmentNotUtf8 { name: String },
    #[error("catalog configuration exceeds the four MiB aggregate bound")]
    AggregateBound,
    #[error("inline catalog configuration exceeds the aggregate bound")]
    InlineAggregateBound,
    #[error("configuration exceeds its 64 KiB bound")]
    DocumentBound,
    #[error("catalog ancestor walk exceeds 64 directories")]
    AncestorWalk,
    #[error("catalog source census exceeds 256 documents")]
    Census,
    #[error("catalog document has no parent")]
    NoParent,
    #[error("configuration has no directory")]
    NoDirectory,
    /// `what` could not be canonicalised.
    #[error("{what} cannot be resolved: {kind:?}")]
    Unresolved { what: &'static str, kind: ErrorKind },
    /// The approved profile capture refused to answer for `what`.
    #[error("approved {what} refused: {kind:?}")]
    Approval { what: &'static str, kind: ErrorKind },
    #[error("{what} is unreadable: {kind:?}")]
    Unreadable { what: &'static str, kind: ErrorKind },
    #[error("{what} is not UTF-8")]
    NotUtf8 { what: &'static str },
    /// The entry itself could not be opened, or was a link or not a file.
    #[error("{0}")]
    Open(#[source] std::io::Error),
    #[error("configuration was replaced while it was read")]
    Replaced,
    #[error("catalog configuration is not a regular file")]
    NotRegular,
    #[error("catalog configuration root is not an object")]
    NotObject,
    #[error("catalog number is not JSON representable")]
    Number,
    #[cfg(feature = "loopback-provider-testkit")]
    #[error("catalog fixture root must be a bounded absolute path")]
    FixtureRootUnbounded,
    #[cfg(feature = "loopback-provider-testkit")]
    #[error("catalog fixture root does not contain the service")]
    FixtureRootOutside,
    #[error("fixture spelling has no source suffix")]
    FixtureSpelling,
    /// An authority path that resolution refused, in its own words.
    #[error("{0}")]
    Authority(String),
    #[error(transparent)]
    Bound(#[from] grapt_config::BoundRefusal),
    #[error(transparent)]
    Path(#[from] grapt_config::PathRefusal),
    #[error(transparent)]
    Decode(#[from] grapt_config::JsoncError),
    #[error(transparent)]
    Cache(#[from] crate::source_cache::SourceError),
}

impl CatalogError {
    /// This refusal, naming the document at `path` after it.
    pub(crate) fn in_document(self, path: impl Into<PathBuf>) -> Self {
        Self::Document {
            reason: Box::new(self),
            path: path.into(),
        }
    }
}

/// Callers whose own results are still strings take the refusal as shown;
/// their signatures stay counted until they are typed in turn.
impl From<CatalogError> for String {
    fn from(error: CatalogError) -> Self {
        error.to_string()
    }
}
