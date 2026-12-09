use crate::dogfood::tools::coding::RelativePathError;
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood::tools) enum PatchError {
    #[error("patch path exceeds 256 bytes")]
    PathBound,
    #[error("patch before_sha256 must be 64 hexadecimal characters")]
    InvalidBeforeHash,
    #[error("patch source must be a regular unlinked file")]
    SourceNotRegularUnlinked,
    #[error("patch source file byte bound exceeded")]
    SourceByteBound,
    #[error("patch update old_text must not be empty")]
    EmptyOldText,
    #[error("patch update source changed after preflight")]
    UpdateSourceChangedOrOversize,
    #[error("patch update old_text not found; reread the file and copy the exact text")]
    OldTextNotFound,
    #[error("patch update result byte bound exceeded")]
    UpdateResultBound,
    #[error("patch plan changed after authorization")]
    PlanChanged,
    #[cfg(feature = "loopback-provider-testkit")]
    #[error("patch interruption fixture exceeded 3000 polls of 10ms")]
    FixturePollsExhausted,
    #[error("patch source escaped workspace")]
    SourceEscaped,
    #[error("patch source path is not UTF-8")]
    SourcePathNotUtf8,
    #[error("patch target escaped workspace")]
    TargetEscaped,
    #[error("patch target has no parent")]
    TargetWithoutParent,
    #[error("unsupported restored file mode")]
    UnsupportedMode,
    #[error("patch escaped workspace")]
    PathEscaped,
    #[error("rename source changed before capture")]
    RenameSourceChanged,
    #[error("patch source has no captured mode")]
    CaptureModeMissing,
    #[error("patch source mode changed after automatic capture")]
    SourceTypeOrModeChanged,
    #[error("create reported no mode")]
    CreateModeMissing,
    #[error("rename reported no mode")]
    RenameModeMissing,
    #[error("another writer owns this stage")]
    StageOwned,
    #[error("stage identity changed; file retained")]
    StageIdentityChanged,
    #[error("stage remained contested after 16 claims")]
    StageContested,
    #[error("stage is not a regular file; entry retained")]
    StageNotRegularUnlinked,
    #[error("diff path escaped workspace")]
    DiffPathEscaped,
    #[error("diff path is not UTF-8")]
    DiffPathNotUtf8,
    #[error("diff preimage byte limit")]
    DiffPreimageBound,
    #[error("diff preimage differs from approved snapshot")]
    DiffPreimageChanged,
    #[error("diff postimage absent")]
    DiffPostimageMissing,
    #[error("this workspace has no alternate patch environment; omit Environment ID")]
    AlternateEnvironment,
    #[error("No files were modified.")]
    EmptyHunks,
    #[error("patch path is not UTF-8")]
    PathNotUtf8,
    #[error("patch path has no parent")]
    PathWithoutParent,
    #[error("patch parent has no parent")]
    ParentWithoutParent,
    #[error("patch parent escaped workspace")]
    ParentEscaped,
    #[error("patch parent is not UTF-8")]
    ParentNotUtf8,
    #[error("patch path has no filename")]
    PathWithoutFilename,
    #[error("patch path is empty")]
    PathWithoutComponents,
    #[error("tool path names protected control metadata")]
    ProtectedMetadata,
    #[error("patch parent is a file")]
    PlannedParentIsFile,
    #[error("patch parent is not an unlinked directory")]
    ParentNotUnlinkedDirectory,
    #[error("patch target is a symlink or reparse point")]
    TargetLink,
    #[error("patch target is a directory")]
    TargetPlannedDirectory,
    #[error("patch target must be a regular unlinked file")]
    TargetNotRegularUnlinked,
    #[error("patch exceeds 64 new parent directories")]
    NewDirectoryBound,
    #[error("patched file exceeds 1 MiB")]
    PatchedFileBound,
    #[error("patch overwrite refuses a read-only file")]
    ReadOnlyOverwrite,
    #[error("patch move executor received a non-move step")]
    NonMoveStep,
    #[error("patch executor received a non-text-patch step")]
    NonTextPatchStep,
    #[error("file effect escaped workspace")]
    FileEffectEscaped,
    #[error("edit target changed before replacement; reread the file")]
    EditTargetChanged,
    #[error("write target changed after authorization")]
    WriteTargetChanged,
    #[error("file mode changed after automatic capture")]
    FileModeChangedAfterCapture,
    #[error("file mode changed before replacement")]
    FileModeChangedBeforeReplace,
    #[error("file effect received a non-write target")]
    NonWriteTarget,
    #[error("coding output byte bound exceeded")]
    OutputBound,
    #[error("patch source metadata unavailable: {0}")]
    SourceMetadata(#[source] std::io::Error),
    #[cfg(feature = "loopback-provider-testkit")]
    #[error("patch fixture marker unavailable: {0}")]
    FixtureMarker(#[source] std::io::Error),
    #[cfg(feature = "loopback-provider-testkit")]
    #[error("patch fixture marker write failed: {0}")]
    FixtureMarkerWrite(#[source] std::io::Error),
    #[cfg(feature = "loopback-provider-testkit")]
    #[error("patch fixture release unavailable: {0}")]
    FixtureRelease(#[source] std::io::Error),
    #[error("delete failed: {0}")]
    Delete(#[source] std::io::Error),
    #[error("rename destination creation failed: {0}")]
    RenameDestination(#[source] std::io::Error),
    #[error("rename source removal failed; both names may exist: {0}")]
    RenameSourceRemoval(#[source] std::io::Error),
    #[error("create refused: {0}")]
    CreateRefused(#[source] std::io::Error),
    #[error("created file metadata unavailable: {0}")]
    CreatedFileMetadata(#[source] std::io::Error),
    #[error("created file mode may be incomplete: {0}")]
    CreatedFileMode(#[source] std::io::Error),
    #[error("create may be incomplete: {0}")]
    IncompleteCreate(#[source] std::io::Error),
    #[error("patched file metadata unavailable: {0}")]
    PatchedFileMetadata(#[source] std::io::Error),
    #[error("stage lock unavailable: {0}")]
    StageLock(#[source] std::io::Error),
    #[error("stale stage could not be reclaimed: {0}")]
    StaleStageRemove(#[source] std::io::Error),
    #[error("patch parent metadata unreadable: {0}")]
    ParentMetadata(#[source] std::io::Error),
    #[error("patch target metadata unreadable: {0}")]
    TargetMetadata(#[source] std::io::Error),
    #[error("patch parent creation refused: {0}")]
    ParentCreate(#[source] std::io::Error),
    #[error("patch creation refused: {0}")]
    TextCreate(#[source] std::io::Error),
    #[error("patch creation may be incomplete: {0}")]
    IncompleteTextCreate(#[source] std::io::Error),
    #[error("patch overwrite metadata unreadable: {0}")]
    OverwriteMetadata(#[source] std::io::Error),
    #[error("patch source: {0}")]
    ReadSource(#[source] crate::tools_local::filesystem::BoundedReadError),
    #[error("patch update source: {0}")]
    ReadUpdateSource(#[source] crate::tools_local::filesystem::BoundedReadError),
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
    ParseText(#[from] crate::tools_local::patch::ParseError),
    #[error("{0}")]
    Read(#[from] crate::tools_local::filesystem::BoundedReadError),
    #[error("{0}")]
    PathResolution(#[from] crate::dogfood::tools::paths::ResolveError),
    #[error("{0}")]
    PathWalk(#[from] crate::tools_local::filesystem::PathWalkError),
    #[error("{0}")]
    CreateTarget(#[from] crate::dogfood::tools::coding::WriteError),
    #[error("{0}")]
    RelativePath(#[from] RelativePathError),
    #[error("{0}")]
    TextUpdate(String),
    #[error("{0}")]
    EditMetadata(String),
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
    #[error("{owner} source metadata unavailable: {source}")]
    OwnerSourceMetadataUnavailable {
        owner: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{owner} source is not writable: {source}")]
    OwnerSourceNotWritable {
        owner: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{owner} source metadata changed: {source}")]
    OwnerSourceMetadataChanged {
        owner: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{owner} temporary file unavailable ({}): {source}", .path.display())]
    OwnerStageCreate {
        owner: String,
        path: PathBuf,
        #[source]
        source: Box<PatchError>,
    },
    #[error("{owner} temporary write failed: {source}")]
    OwnerStageWrite {
        owner: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{owner} replacement failed; original retained: {source}")]
    OwnerReplace {
        owner: String,
        #[source]
        source: std::io::Error,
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

impl From<PatchError> for String {
    fn from(error: PatchError) -> Self {
        error.to_string()
    }
}

impl From<PatchError> for crate::dogfood::tools::mcp_call::EffectFailure {
    fn from(error: PatchError) -> Self {
        Self::from_source(grapt_types::ToolFailureReason::EffectFailed, error)
    }
}
