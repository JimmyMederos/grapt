use std::error::Error;

#[derive(Debug, thiserror::Error)]
pub enum EvidenceError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Decode(#[source] Box<dyn Error + Send + Sync>),
    #[error("{0}")]
    SessionRecord(#[from] grapt_session::SessionStoreError),
    #[error("invalid session JSON: {0}")]
    SessionJson(#[source] serde_json::Error),
    #[error("unreadable native mail binding")]
    MailBindingJson(#[source] serde_json::Error),
    #[error("required evidence table {0} is absent; cleanup does not repair schemas")]
    MissingRequiredTable(&'static str),
    #[error("unfamiliar session-bearing evidence table {0}")]
    UnfamiliarSessionTable(String),
    #[error("invalid session: {0}")]
    SessionId(#[source] grapt_types::IdError),
    #[error("invalid event id: {0}")]
    EventId(#[source] grapt_types::IdError),
    #[error("invalid cursor session: {0}")]
    CursorSessionId(#[source] grapt_types::IdError),
    #[error("invalid operational session: {0}")]
    OperationalSessionId(#[source] grapt_types::IdError),
    #[error("invalid lineage identity: {0}")]
    LineageId(#[source] grapt_types::IdError),
    #[error("invalid mail session: {0}")]
    MailSessionId(#[source] grapt_types::IdError),
    #[error("invalid config session: {0}")]
    ConfigSessionId(#[source] grapt_types::IdError),
    #[error("invalid session parent: {0}")]
    ParentSessionId(#[source] grapt_types::IdError),
    #[error("invalid event sequence")]
    EventSequence(#[source] std::num::ParseIntError),
    #[error("invalid event timestamp")]
    EventTimestamp(#[source] std::num::ParseIntError),
    #[error("invalid cursor sequence")]
    CursorSequence(#[source] std::num::ParseIntError),
    #[error("cleanup statement budget exceeded; nothing may be removed")]
    StatementBudget,
    #[error("cleanup row budget exceeded; nothing may be removed")]
    RowBudget,
    #[error("cleanup byte budget exceeded; nothing may be removed")]
    ByteBudget,
    #[error("cleanup column metadata budget exceeded")]
    ColumnMetadataBudget,
    #[error("cleanup encountered missing or oversized evidence")]
    MissingOrOversizedCell,
    #[error("cleanup session budget exceeded")]
    SessionBudget,
    #[error("session cursor and durable event tail disagree")]
    CursorTailMismatch,
    #[error("session event history has no matching cursor")]
    MissingCursor,
    #[error("operational evidence names a session without inspectable history")]
    OperationalSessionWithoutHistory,
    #[error("invalid receipt bound")]
    InvalidReceiptBound,
    #[error("missing or oversized receipt bytes")]
    MissingOrOversizedReceipt,
    #[error("receipt columns disagree with their canonical owner record")]
    ReceiptOwnerMismatch,
    #[error("receipt marker ordering is malformed")]
    MalformedReceiptMarkerOrder,
    #[error("receipt terminal payload identity differs from its aggregate")]
    ReceiptTerminalIdentityMismatch,
    #[error("unfamiliar SQL object name prevents evidence inspection")]
    UnfamiliarSqlObject,
    #[error("cleanup schema budget exceeded")]
    SchemaBudget,
    #[error("permission HTTP evidence has no owning request")]
    HttpPermissionWithoutRequest,
    #[error("legacy baseline lacks its lineage source")]
    MissingLegacyLineage,
    #[error("native mail binding lacks recipient")]
    MissingMailRecipient,
    #[error("native mail binding lacks project")]
    MissingMailProject,
    #[error("work payload identity differs from its aggregate")]
    WorkIdentityMismatch,
    #[error("missing inbox fact")]
    MissingInboxFact,
    #[error("missing permission fact")]
    MissingPermissionFact,
    #[error("missing form fact")]
    MissingFormFact,
    #[error("session status identity differs from its aggregate")]
    StatusIdentityMismatch,
    #[error("work history has missing or contradictory lifecycle evidence")]
    IncompleteOrContradictoryWorkHistory,
    #[error("duplicate form admission")]
    DuplicateFormAdmission,
    #[error("form suspension without admission")]
    FormSuspensionWithoutAdmission,
    #[error("form suspension without pending form")]
    FormSuspensionWithoutPendingForm,
    #[error("invalid form answer")]
    InvalidFormAnswer,
    #[error("form terminal without admission")]
    FormTerminalWithoutAdmission,
    #[error("duplicate form terminal")]
    DuplicateFormTerminal,
    #[error("config binding identity differs")]
    ConfigBindingIdentityMismatch,
    #[error("instruction delta envelope is malformed")]
    MalformedInstructionDelta,
    #[error("missing instruction delta")]
    MissingInstructionDelta,
    #[error("negative timestamp or incomplete/duplicate session sequence")]
    NegativeTimestampOrNoncontiguousSequence,
    #[error("session contains activity after its tombstone")]
    ActivityAfterTombstone,
    #[error("unfamiliar seed version prevents complete lineage inspection")]
    UnfamiliarSeedVersion,
    #[error("session work has no seed")]
    WorkWithoutSeed,
    #[error("session payload identity differs from its aggregate")]
    SessionIdentityMismatch,
    #[error("unsupported lifecycle version")]
    UnsupportedLifecycleVersion,
    #[error("unsupported lifecycle event")]
    UnsupportedLifecycleEvent,
    #[error("duplicate or misplaced session seed")]
    DuplicateOrMisplacedSeed,
    #[error("missing or invalid seed timestamp")]
    MissingOrInvalidSeedTimestamp,
    #[error("session lifecycle update has no seed")]
    LifecycleWithoutSeed,
    #[error("empty execution identity")]
    EmptyExecutionIdentity,
    #[error("execution has no matching session seed")]
    ExecutionWithoutSeed,
    #[error("execution terminal payload is malformed")]
    MalformedExecutionTerminal,
    #[error("overlapping or duplicated execution start")]
    OverlappingOrDuplicateExecutionStart,
    #[error("execution terminal has no matching open execution")]
    ExecutionTerminalWithoutStart,
    #[error("execution has no sequence")]
    ExecutionWithoutSequence,
    #[error("invalid session parent identity")]
    InvalidSessionParent,
    #[error("missing seed field")]
    MissingSeedField,
    #[error("seed info.id differs from its aggregate")]
    SeedIdentityMismatch,
    #[error("invalid seed project")]
    InvalidSeedProject,
    #[error("invalid workspace")]
    InvalidWorkspace,
    #[error("empty workspace identity")]
    EmptyWorkspaceIdentity,
    #[error("invalid slug")]
    InvalidSlug,
    #[error("invalid agent")]
    InvalidAgent,
    #[error("tool attempt belongs to a different assistant message")]
    ToolAttemptMessageMismatch,
    #[error("tool identity is duplicated or differs from its aggregate")]
    DuplicateOrMismatchedToolIdentity,
    #[error("nested tool admission has no pending parent or repeats an identity")]
    NestedAdmissionWithoutParentOrDuplicate,
    #[error("tool terminal has no matching pending admission")]
    ToolTerminalWithoutAdmission,
    #[error("tool terminal lacks input identity")]
    ToolTerminalWithoutInput,
    #[error("unsupported tool lifecycle")]
    UnsupportedToolLifecycle,
    #[error("tool content has no matching pending input identity")]
    ToolContentWithoutPendingInput,
}

impl EvidenceError {
    pub(super) fn decoded(source: impl Error + Send + Sync + 'static) -> Self {
        Self::Decode(Box::new(source))
    }
}
