use crate::checkpoint::ProviderRefusal;

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum FileUndoError {
    #[error("file effect output is not an object")]
    OutputNotObject,
    #[error("file checkpoint selected different paths")]
    CapturePathMismatch,
    #[error("file undo target exceeds its manifest byte bound")]
    RestoreManifestBound,
    #[error("original file receipt exceeds its byte bound")]
    OriginalReceiptBound,
    #[error("files changed during automatic file capture")]
    AutomaticCaptureChanged,
    #[error("a failed step created a file whose bytes are uncertain")]
    PartialCreateUncertain,
    #[error("invalid applied patch receipt")]
    InvalidPatchReceiptShape,
    #[error("unsupported patch receipt version")]
    UnsupportedReceiptVersion,
    #[error("invalid patch receipt identity")]
    InvalidReceiptIdentity,
    #[error("invalid checkpoint identity")]
    InvalidCheckpointIdentity,
    #[error("invalid checkpoint reference")]
    InvalidCheckpointReference,
    #[error("patch receipt origin is missing")]
    MissingReceiptOriginField,
    #[error("invalid checkpoint availability")]
    InvalidAvailability,
    #[error("patch completeness is absent")]
    InvalidCompleteness,
    #[error("applied patch path bound exceeded")]
    InvalidAppliedPathCount,
    #[error("invalid applied patch path")]
    InvalidAppliedPath,
    #[error("applied patch paths are duplicated or unsorted")]
    UnorderedOrDuplicateAppliedPaths,
    #[error("a completed patch receipt has no applied paths")]
    CompletedReceiptWithoutPaths,
    #[error("file undo requires 1–128 recorded patches")]
    UndoReceiptCount,
    #[error("patch receipt belongs to another user prompt")]
    ForeignPrompt,
    #[error("patch receipt has no capture origin")]
    MissingCaptureOrigin,
    #[error("the worktree or Git baseline changed between this turn’s patches")]
    CaptureOriginChanged,
    #[error("missing before-image")]
    MissingBeforeImage,
    #[error("missing postcondition")]
    MissingPostcondition,
    #[error("patch checkpoint has foreign coordinates")]
    ForeignCheckpointCoordinates,
    #[error("applied path has no before-image")]
    AppliedPathMissingBeforeImage,
    #[error("applied path has no postcondition")]
    AppliedPathMissingPostcondition,
    #[error("file changed between the turn’s patches; automatic undo would discard another edit")]
    DiscontinuousPatchImages,
    #[error("turn exceeds its 32-file undo bound")]
    TurnFileBound,
    #[error("the turn has no net patch file changes")]
    NoNetPatchChanges,
    #[error("undo path is empty or too long")]
    PathEmptyOrTooLong,
    #[error("undo path escapes the workspace")]
    PathEscapes,
    #[error("undo path names protected control metadata")]
    PathNotUtf8OrProtected,
    #[error("undo path exceeds its depth bound")]
    PathDepthBound,
    #[error("undo refuses links and reparse points")]
    LinkedUndoPath,
    #[cfg(unix)]
    #[error("undo capture refuses files with multiple hard links")]
    MultipleHardLinks,
    #[error("undo supports regular unlinked files up to 1 MiB")]
    NonregularLinkedOrOversizeFile,
    #[error("undo file grew beyond its bound")]
    FileGrewBeyondBound,
    #[error("undo capture requires 1–32 paths")]
    InvalidCapturePathCount,
    #[error("undo path is not UTF-8")]
    CapturePathNotUtf8,
    #[error("undo capture repeats a path")]
    RepeatedCapturePath,
    #[error("invalid checkpoint capture bound")]
    InvalidCaptureBound,
    #[error("checkpoint capture was truncated")]
    TruncatedCapture,
    #[error("checkpoint identity is invalid")]
    InvalidSavedIdentity,
    #[error("checkpoint manifest exceeds its bound")]
    ManifestBound,
    #[error("checkpoint payload exceeds its bound")]
    PayloadBound,
    #[error("checkpoint artifact metadata differs from its capture")]
    ArtifactMetadataMismatch,
    #[error("invalid checkpoint read bound")]
    InvalidReadBound,
    #[error("checkpoint read exceeded its bound")]
    ReadExceededBound,
    #[error("checkpoint paging did not advance")]
    PagingDidNotAdvance,
    #[error("checkpoint exceeded its page bound")]
    PageCountBound,
    #[error("invalid checkpoint artifact identity")]
    InvalidArtifactIdentity,
    #[error("invalid checkpoint manifest object")]
    InvalidManifestShape,
    #[error("unsupported checkpoint manifest")]
    UnsupportedManifestVersion,
    #[error("invalid checkpoint root")]
    InvalidRoot,
    #[error("checkpoint root is not absolute")]
    RootNotAbsolute,
    #[error("missing or oversized checkpoint input")]
    InvalidInputLengthOrKind,
    #[error("checkpoint origin field is missing")]
    MissingManifestOriginField,
    #[error("checkpoint origin names another root")]
    OriginRootMismatch,
    #[error("missing checkpoint files")]
    MissingFiles,
    #[error("missing checkpoint preconditions")]
    MissingPreconditionsField,
    #[error("checkpoint preconditions select different paths")]
    PreconditionsPathMismatch,
    #[error("checkpoint path bound exceeded")]
    InvalidPathCount,
    #[error("invalid checkpoint file")]
    InvalidFileShape,
    #[error("missing checkpoint path")]
    MissingFilePath,
    #[error("checkpoint paths are duplicated or unsorted")]
    UnorderedOrDuplicateCheckpointPaths,
    #[error("invalid checkpoint blob identity")]
    InvalidBlobIdentity,
    #[error("invalid checkpoint blob length")]
    InvalidBlobLength,
    #[error("invalid checkpoint digest")]
    InvalidBlobDigest,
    #[error("invalid checkpoint content reference")]
    InvalidContentReference,
    #[error("invalid checkpoint file hash")]
    InvalidFileHash,
    #[error("invalid checkpoint mode")]
    InvalidFileMode,
    #[error("checkpoint origin does not pin an exact Git branch state")]
    InexactGitBranch,
    #[error("checkpoint origin does not pin a readable baseline")]
    UnreadableBaseline,
    #[error("invalid checkpoint origin")]
    InvalidOriginShape,
    #[error("missing worktree origin")]
    MissingWorktreeOrigin,
    #[error("invalid checkpoint origin path")]
    InvalidOriginPath,
    #[error("checkpoint origin path is not absolute")]
    RelativeOriginPath,
    #[error("invalid checkpoint worktree origin")]
    InvalidWorktreeOrigin,
    #[error("missing baseline origin")]
    MissingBaselineOrigin,
    #[error("invalid checkpoint Git commit")]
    InvalidOriginCommit,
    #[error("invalid checkpoint branch")]
    InvalidOriginBranchShape,
    #[error("invalid checkpoint branch name")]
    InvalidOriginBranchName,
    #[error("invalid checkpoint branch origin")]
    InvalidBranchOrigin,
    #[error("invalid checkpoint baseline origin")]
    InvalidBaselineOrigin,
    #[error("checkpoint origin is not canonical")]
    OriginNotCanonical,
    #[error("file undo requires its service profile outside the workspace")]
    ServiceInsideWorkspace,
    #[error("checkpoint root is not UTF-8")]
    RootNotUtf8,
    #[error("checkpoint capture identity is invalid")]
    InvalidCaptureIdentity,
    #[error("automatic patch checkpoint could not capture this workspace exactly; file undo is unavailable for this call")]
    NoExactCapture,
    #[error("undo identity is invalid")]
    InvalidUndoIdentity,
    #[error("provider identity")]
    InvalidProviderIdentity,
    #[error("provider version")]
    InvalidProviderVersion,
    #[error("undo expiry exceeds clock range")]
    UndoExpiryOverflow,
    #[error("restore journal refusal has invalid state")]
    JournalRefusalNotTerminal,
    #[error("This turn’s patch files were already restored; use /redo to re-apply the undone edits. Conversation history is unchanged.")]
    AlreadyApplied,
    #[error("There is no applied file undo to redo for the latest edited turn. Run /undo first. Nothing changed.")]
    NothingToRedo,
    #[error(
        "The undone edits were already re-applied; run /undo to undo them again. Nothing changed."
    )]
    RedoAlreadyApplied,
    #[error("This turn reached its bound of 128 file undo and redo attempts; no further file restore will run for it.")]
    RestoreCycleBound,
    #[error("A file undo or redo of this turn has uncertain partial effects; inspect the files. Its journal prevents any further undo or redo of this turn.")]
    Quarantined,
    #[error("undo target has no post-patch preconditions")]
    MissingUndoPreconditions,
    #[error("files changed after the reviewed preview; nothing more was written")]
    FilesChangedSincePreview,
    #[error("checkpoint before-image hash differs from its receipt")]
    BeforeImageMismatch,
    #[error("file changed while undo was applying")]
    FileChangedDuringRestore,
    #[error("undo target has no parent")]
    UndoTargetWithoutParent,
    #[cfg(not(any(unix, windows)))]
    #[error("undo durability is unsupported on this platform")]
    UnsupportedDurability,
    #[error("checkpoint capture has a different root or lane")]
    CaptureRootOrLaneMismatch,
    #[error("files changed during checkpoint capture")]
    ChangedFilesOrRestoreTarget,
    #[error("rescue capture has no exact restore target")]
    MissingRescueTarget,
    #[cfg(feature = "loopback-provider-testkit")]
    #[error("undo fixture exceeded 3000 polls of 10ms")]
    UndoFixturePollsExhausted,
    #[error("patch artifact is not complete")]
    IncompleteReceiptArtifact,
    #[error("patch receipt has an unsupported version")]
    UnsupportedEventVersion,
    #[error("patch receipt exceeds its event read bound")]
    ReceiptEventReadBound,
    #[error("patch receipt belongs to another Session")]
    ForeignSession,
    #[error("this Session has no recorded patch files to undo")]
    NoRecordedPatchFiles,
    #[error("turn exceeds its 128-patch undo bound")]
    TurnReceiptBound,
    #[error("patch receipt has foreign or duplicate call coordinates")]
    ForeignOrDuplicateCall,
    #[error("settle pending input before file undo")]
    PendingInput,
    #[error("patch files changed since the undo preview; preview again")]
    SelectionChanged,
    #[error("file undo lacks exact native approval or workspace custody")]
    MissingApprovalOrCustody,
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    ArtifactCapture(#[from] grapt_store::artifact::CaptureError),
    #[error("{0}")]
    ArtifactStat(#[from] grapt_store::artifact::StatError),
    #[error("{0}")]
    ArtifactFetch(#[from] grapt_store::artifact::FetchError),
    #[error("{0}")]
    Identity(#[from] grapt_types::IdError),
    #[error("{0}")]
    Journal(#[from] crate::checkpoint::JournalError),
    #[error("{0}")]
    Engine(#[from] crate::checkpoint::CheckpointError),
    #[error("{0}")]
    Product(#[from] crate::checkpoint::CheckpointProductError),
    #[error("{0}")]
    ReceiptPayload(#[from] grapt_store::event::session_tool_terminal::PayloadError),
    #[error("{0}")]
    RecordReceipt(#[from] grapt_session::patch_receipt::PatchReceiptError),
    #[error("undo path is unreadable: {0}")]
    UnreadablePath(#[source] std::io::Error),
    #[error("undo file is unreadable: {0}")]
    UnreadableFile(#[source] std::io::Error),
    #[error("file undo is unavailable for this turn: {0}")]
    UnavailableReceipt(String),
    #[error("{0:?}")]
    Provider(crate::checkpoint::ProviderRefusal),
    #[error("{0}")]
    ProviderLoad(#[source] Box<LoadError>),
    #[error("Unavailable")]
    ProviderFilesUnreadable(#[source] Box<FileUndoError>),
    #[error("File undo refused: files changed after the recorded tool call. Inspect your edits before retrying.")]
    UndoPreconditionsChanged(#[source] crate::checkpoint::CheckpointProductError),
    #[error("patch receipt owner stopped: {0}")]
    ReceiptOwnerStopped(#[source] tokio::task::JoinError),
    #[error("receipt commit is unconfirmed: {0}")]
    ReceiptCommitUnconfirmed(#[source] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    ReceiptGateway(#[source] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    UnsettledEffects(String),
}

impl From<LoadError> for FileUndoError {
    fn from(error: LoadError) -> Self {
        Self::ProviderLoad(Box::new(error))
    }
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum LoadError {
    #[error("WrongRoot")]
    WrongRoot,
    #[error("CheckpointUnknown")]
    Manifest(#[source] FileUndoError),
}

impl LoadError {
    pub(super) fn refusal(self) -> ProviderRefusal {
        match self {
            Self::WrongRoot => ProviderRefusal::WrongRoot,
            Self::Manifest(_) => ProviderRefusal::CheckpointUnknown,
        }
    }
}
