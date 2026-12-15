use grapt_engine::checkpoint::ProviderRefusal;

#[derive(Debug, thiserror::Error)]
pub(crate) enum FileUndoError {
    /// A recorded value that fails its own validation, named by what it is.
    #[error("invalid {0}")]
    Invalid(&'static str),
    /// A required recorded value is absent.
    #[error("missing {0}")]
    Missing(&'static str),
    /// A checkpoint manifest, origin or capture that cannot stand as recorded.
    #[error("checkpoint {0}")]
    Checkpoint(&'static str),
    /// A patch receipt that cannot anchor file undo.
    #[error("patch receipt {0}")]
    PatchReceipt(&'static str),
    /// The applied paths a patch receipt records.
    #[error("applied patch {0}")]
    AppliedPatch(&'static str),
    /// An undo path, file, capture or target outside what undo restores.
    #[error("undo {0}")]
    Undo(&'static str),
    /// File undo as a whole cannot run here.
    #[error("file undo {0}")]
    FileUndo(&'static str),
    /// A turn holds more than file undo restores at once.
    #[error("turn exceeds its {0} undo bound")]
    TurnBound(&'static str),
    #[error("unsupported {0}")]
    Unsupported(&'static str),
    /// Files moved underneath a capture, preview or restore.
    #[error("{what} changed {when}")]
    Changed {
        what: &'static str,
        when: &'static str,
    },
    /// An undo path or file that could not be read.
    #[error("undo {what} is unreadable: {source}")]
    Unreadable {
        what: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("file effect output is not an object")]
    OutputNotObject,
    #[error("file checkpoint selected different paths")]
    CapturePathMismatch,
    #[error("original file receipt exceeds its byte bound")]
    OriginalReceiptBound,
    #[error("a failed step created a file whose bytes are uncertain")]
    PartialCreateUncertain,
    #[error("patch completeness is absent")]
    InvalidCompleteness,
    #[error("a completed patch receipt has no applied paths")]
    CompletedReceiptWithoutPaths,
    #[error("patch checkpoint has foreign coordinates")]
    ForeignCheckpointCoordinates,
    #[error("the turn has no net patch file changes")]
    NoNetPatchChanges,
    #[error("automatic patch checkpoint could not capture this workspace exactly; file undo is unavailable for this call")]
    NoExactCapture,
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
    #[error("rescue capture has no exact restore target")]
    MissingRescueTarget,
    #[error("patch artifact is not complete")]
    IncompleteReceiptArtifact,
    #[error("this Session has no recorded patch files to undo")]
    NoRecordedPatchFiles,
    #[error("settle pending input before file undo")]
    PendingInput,
    #[error("patch receipt belongs to another user prompt")]
    ForeignPrompt,
    #[error("the worktree or Git baseline changed between this turn’s patches")]
    CaptureOriginChanged,
    #[error("file changed between the turn’s patches; automatic undo would discard another edit")]
    DiscontinuousPatchImages,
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
    Journal(#[from] grapt_engine::checkpoint::JournalError),
    #[error("{0}")]
    Engine(#[from] grapt_engine::checkpoint::CheckpointError),
    #[error("{0}")]
    Product(#[from] grapt_engine::checkpoint::CheckpointProductError),
    #[error("{0}")]
    ReceiptPayload(#[from] grapt_store::event::session_tool_terminal::PayloadError),
    #[error("{0}")]
    RecordReceipt(#[from] grapt_session::patch_receipt::PatchReceiptError),
    #[error("file undo is unavailable for this turn: {0}")]
    UnavailableReceipt(String),
    #[error("{0:?}")]
    Provider(grapt_engine::checkpoint::ProviderRefusal),
    #[error("{0}")]
    ProviderLoad(#[source] Box<LoadError>),
    #[error("Unavailable")]
    ProviderFilesUnreadable(#[source] Box<FileUndoError>),
    #[error("File undo refused: files changed after the recorded tool call. Inspect your edits before retrying.")]
    UndoPreconditionsChanged(#[source] grapt_engine::checkpoint::CheckpointProductError),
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
pub(crate) enum LoadError {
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
