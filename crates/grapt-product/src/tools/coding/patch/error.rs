use crate::tools::coding::RelativePathError;
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum PatchError {
    /// A path that resolves outside the workspace.
    #[error("{0} escaped workspace")]
    Escaped(&'static str),
    /// A path the patch must name as text.
    #[error("{0} is not UTF-8")]
    NotUtf8(&'static str),
    /// A path without the parent directory a step needs.
    #[error("{0} has no parent")]
    NoParent(&'static str),
    #[error("patch destination parent directory {} does not exist", .0.display())]
    MissingParent(PathBuf),
    #[error("{source}. Write created these workspace directories before failing: {paths:?}")]
    CreatedParents {
        paths: Vec<PathBuf>,
        #[source]
        source: Box<PatchError>,
    },
    /// A filesystem entry of a kind the step refuses.
    #[error("{what} is {is}")]
    Kind {
        what: &'static str,
        is: &'static str,
    },
    /// An entry that must be a regular file with one link.
    #[error("{0} must be a regular unlinked file")]
    MustBeRegular(&'static str),
    /// A file or plan that moved after it was checked.
    #[error("{what} changed {when}")]
    Changed {
        what: &'static str,
        when: &'static str,
    },
    /// A patch past one of its fixed bounds.
    #[error("{what} exceeds {bound}")]
    Exceeds {
        what: &'static str,
        bound: &'static str,
    },
    /// Bytes past the bound of what holds them.
    #[error("{0} byte bound exceeded")]
    ByteBound(&'static str),
    /// A file step that did not report the mode it left.
    #[error("{0} reported no mode")]
    ModeUnreported(&'static str),
    /// A step routed to an executor that cannot run it.
    #[error("{executor} received a {step}")]
    UnexpectedStep {
        executor: &'static str,
        step: &'static str,
    },
    /// A diff whose images do not match what was approved.
    #[error("diff {0}")]
    Diff(&'static str),
    /// A filesystem operation that failed, named by what it was doing.
    #[error("{op}: {source}")]
    FileIo {
        op: &'static str,
        #[source]
        source: std::io::Error,
    },
    /// A staged replacement owned by `owner` whose filesystem step failed.
    #[error("{owner} {op}: {source}")]
    OwnerIo {
        owner: String,
        op: &'static str,
        #[source]
        source: std::io::Error,
    },
    /// A bounded read of a patch input that failed.
    #[error("{what}: {source}")]
    ReadBounded {
        what: &'static str,
        #[source]
        source: grapt_tools::local::BoundedReadError,
    },
    #[error("patch before_sha256 must be 64 hexadecimal characters")]
    InvalidBeforeHash,
    #[error("patch update old_text must not be empty")]
    EmptyOldText,
    #[error("patch update old_text not found; reread the file and copy the exact text")]
    OldTextNotFound,
    #[cfg(feature = "loopback-provider-testkit")]
    #[error("patch interruption fixture exceeded 3000 polls of 10ms")]
    FixturePollsExhausted,
    #[error("unsupported restored file mode")]
    UnsupportedMode,
    #[error("patch source has no captured mode")]
    CaptureModeMissing,
    #[error("another writer owns this stage")]
    StageOwned,
    #[error("stage identity changed; file retained")]
    StageIdentityChanged,
    #[error("stage remained contested after 16 claims")]
    StageContested,
    #[error("this workspace has no alternate patch environment; omit Environment ID")]
    AlternateEnvironment,
    #[error("No files were modified.")]
    EmptyHunks,
    #[error("patch path has no filename")]
    PathWithoutFilename,
    #[error("tool path names protected control metadata")]
    ProtectedMetadata,
    #[error("patch overwrite refuses a read-only file")]
    ReadOnlyOverwrite,
    #[error("patch update source is not UTF-8: {0}")]
    UpdateSourceUtf8(#[source] std::str::Utf8Error),
    #[error("patch source is not UTF-8: {0}")]
    TextSourceUtf8(#[source] std::string::FromUtf8Error),
    #[error("tool input is invalid: {0}")]
    InvalidInput(#[source] serde_json::Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    ParseText(#[from] grapt_tools::local::patch::ParseError),
    #[error("{0}")]
    Read(#[from] grapt_tools::local::BoundedReadError),
    #[error("{0}")]
    PathResolution(#[from] crate::tools::paths::ResolveError),
    #[error("{0}")]
    PathWalk(#[from] grapt_tools::local::PathWalkError),
    #[error("{0}")]
    CreateTarget(#[from] crate::tools::coding::WriteError),
    #[error("{0}")]
    RelativePath(#[from] RelativePathError),
    #[error("{0}")]
    TextUpdate(#[from] grapt_tools::local::patch::PatchMatchError),
    #[error("edit receipt lost its exact match")]
    EditMetadata,
    #[error("patch operation {index} repeats path {}; each path may appear once", .path.display())]
    RepeatedPath { index: usize, path: PathBuf },
    #[error("patch stale source hash at {requested}; expected {expected}, actual {actual}")]
    StaleHash {
        requested: String,
        expected: String,
        actual: String,
    },
    #[error("patch update old_text occurs {0} times; add surrounding lines to make it unique")]
    RepeatedOldText(usize),
    #[error("patch update hunks overlap in {}; use one hunk covering the shared text", .path.display())]
    OverlappingHunks { path: PathBuf },
    #[error("patch partial failure at operation {index} ({label}): {source}; applied={applied:?}. {recovery}")]
    Partial {
        index: usize,
        label: String,
        #[source]
        source: Box<PatchError>,
        applied: Vec<String>,
        recovery: &'static str,
    },
    #[error("{0} refuses to replace a read-only file")]
    ReadOnlySource(String),
    #[error("{0} target has no filename")]
    OwnerTargetWithoutFilename(String),
    #[error("{owner} temporary file unavailable ({}): {source}", .path.display())]
    OwnerStageCreate {
        owner: String,
        path: PathBuf,
        #[source]
        source: Box<PatchError>,
    },
    #[error("patch source {0} does not exist")]
    TextSourceMissing(String),
    #[error("move destination {} was written; source {} could not be removed: {source}", .to.display(), .from.display())]
    MoveSourceRemoval {
        from: PathBuf,
        to: PathBuf,
        #[source]
        source: Box<PatchError>,
    },
    #[cfg(test)]
    #[error("injected filesystem failure")]
    InjectedStepFailure,
    #[cfg(test)]
    #[error("injected create write failure")]
    InjectedCreateWriteFailure,
}

impl PatchError {
    /// The failure of the filesystem step `op`, for `map_err`.
    pub(in crate::tools) fn io(op: &'static str) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::FileIo { op, source }
    }

    /// The failed bounded read of `what`, for `map_err`.
    pub(in crate::tools) fn read(
        what: &'static str,
    ) -> impl FnOnce(grapt_tools::local::BoundedReadError) -> Self {
        move |source| Self::ReadBounded { what, source }
    }
}

impl From<PatchError> for String {
    fn from(error: PatchError) -> Self {
        error.to_string()
    }
}

impl From<PatchError> for crate::tools::mcp_call::EffectFailure {
    fn from(error: PatchError) -> Self {
        Self::from_source(grapt_types::ToolFailureReason::EffectFailed, error)
    }
}
