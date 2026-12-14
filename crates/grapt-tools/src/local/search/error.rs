//! Why a search, listing or ignore-rule load refused, naming the path it concerns.

use std::io;
use std::path::PathBuf;

use super::ignore_rules::IgnoreError;
use super::pattern::GlobError;
use crate::local::PathWalkError;

#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error(transparent)]
    Glob(#[from] GlobError),
    #[error(transparent)]
    Links(#[from] PathWalkError),
    #[error(transparent)]
    Ignore(#[from] IgnoreError),
    /// A fixed refusal that names no path.
    #[error("{0}")]
    Refused(&'static str),
    /// A refusal about one displayed workspace path.
    #[error("{}", .refusal.describe(.display))]
    Path {
        refusal: PathRefusal,
        display: String,
    },
    /// Reading a directory or an entry's metadata failed in a strict search.
    #[error("search {op} {} ({display}): {source}", io_reason(.source))]
    Io {
        op: SearchIo,
        display: String,
        #[source]
        source: io::Error,
    },
    #[error("search entry unreadable in {display}: {source}")]
    EntryUnreadable {
        display: String,
        #[source]
        source: io::Error,
    },
    #[error("list directory unavailable ({}): {source}", .directory.display())]
    ListUnavailable {
        directory: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The result could not be encoded within its bound, optionally for a scope.
    #[error("{source}{}", .scope.as_ref().map(|scope| format!(" in {scope}")).unwrap_or_default())]
    Output {
        #[source]
        source: OutputError,
        scope: Option<String>,
    },
}

/// The traversal step whose I/O failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SearchIo {
    #[error("directory")]
    Directory,
    #[error("metadata")]
    Metadata,
}

/// A refusal about one path, carrying the recovery its text names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRefusal {
    Linked,
    DepthBound,
    EntryBound,
    SkippedBound,
    PathBound,
    NotUtf8,
    FilenameNotUtf8,
    NotPortable,
    NonRegular,
    EntryEscapedScope,
    FileEscapedWorkspace,
    GrepEscapedWorkspace,
}

impl PathRefusal {
    fn describe(self, display: &str) -> String {
        match self {
            Self::Linked => format!("search refuses symlinks and reparse points: {display}"),
            Self::DepthBound => format!("search traversal depth bound exceeded: {display}"),
            Self::EntryBound => format!(
                "search traversal entry bound exceeded in {display}; narrow path or exclude build output"
            ),
            Self::SkippedBound => format!(
                "search skipped-report bound exceeded at {display}; narrow scope or exclusions"
            ),
            Self::PathBound => format!("search path byte bound exceeded: {display}"),
            Self::NotUtf8 => format!("search path is not UTF-8: {display}"),
            Self::FilenameNotUtf8 => format!("search filename is not UTF-8: {display}"),
            Self::NotPortable => format!(
                "search filename cannot be represented as a portable tool path: {display}"
            ),
            Self::NonRegular => format!("search encountered a non-regular file: {display}"),
            Self::EntryEscapedScope => format!("search entry escaped scope: {display}"),
            Self::FileEscapedWorkspace => format!("search file escaped workspace: {display}"),
            Self::GrepEscapedWorkspace => format!("grep path escaped workspace: {display}"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OutputError {
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("coding output byte bound exceeded")]
    Bound,
}

pub(super) fn io_reason(error: &io::Error) -> &'static str {
    if error.kind() == io::ErrorKind::NotFound {
        "absent"
    } else {
        "unreadable"
    }
}
