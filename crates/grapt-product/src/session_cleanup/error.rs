use std::error::Error;

/// Why cleanup refused to inspect session evidence. Every refusal removes
/// nothing; the message names the evidence that could not be trusted.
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
    /// A stored identity column that does not parse, named by its role.
    #[error("invalid {what}: {source}")]
    Identity {
        what: &'static str,
        #[source]
        source: grapt_types::IdError,
    },
    /// A stored number column that does not parse, named by its role.
    #[error("invalid {what}")]
    Number {
        what: &'static str,
        #[source]
        source: std::num::ParseIntError,
    },
    /// A scan bound whose breach leaves the removal plan incomplete.
    #[error("cleanup {0} budget exceeded; nothing may be removed")]
    RemovalBudget(&'static str),
    /// An inspection bound past which cleanup stops reading.
    #[error("cleanup {0} budget exceeded")]
    Budget(&'static str),
    /// A required evidence fact or field that is absent.
    #[error("missing {0}")]
    Missing(&'static str),
    /// A field whose value is not of the shape its owner requires.
    #[error("invalid {0}")]
    Invalid(&'static str),
    /// A payload whose identity disagrees with the aggregate that holds it.
    #[error("{0} identity differs from its aggregate")]
    IdentityMismatch(&'static str),
    #[error("empty {0} identity")]
    EmptyIdentity(&'static str),
    #[error("duplicate {0}")]
    Duplicate(&'static str),
    #[error("unsupported {0}")]
    Unsupported(&'static str),
    #[error("{0} is malformed")]
    Malformed(&'static str),
    /// A version or name this build cannot read, so it cannot prove absence.
    #[error("unfamiliar {what} prevents {prevents}")]
    Unfamiliar {
        what: &'static str,
        prevents: &'static str,
    },
    /// A lifecycle step whose predecessor is absent.
    #[error("{what} without {predecessor}")]
    Without {
        what: &'static str,
        predecessor: &'static str,
    },
    /// Evidence whose owning or preceding record is absent.
    #[error("{what} has no {owner}")]
    HasNo {
        what: &'static str,
        owner: &'static str,
    },
    /// A record missing a field it must carry.
    #[error("{what} lacks {field}")]
    Lacks {
        what: &'static str,
        field: &'static str,
    },
    #[error("cleanup encountered missing or oversized evidence")]
    MissingOrOversizedCell,
    #[error("session cursor and durable event tail disagree")]
    CursorTailMismatch,
    #[error("operational evidence names a session without inspectable history")]
    OperationalSessionWithoutHistory,
    #[error("missing or oversized receipt bytes")]
    MissingOrOversizedReceipt,
    #[error("receipt columns disagree with their canonical owner record")]
    ReceiptOwnerMismatch,
    #[error("work history has missing or contradictory lifecycle evidence")]
    IncompleteOrContradictoryWorkHistory,
    #[error("config binding identity differs")]
    ConfigBindingIdentityMismatch,
    #[error("negative timestamp or incomplete/duplicate session sequence")]
    NegativeTimestampOrNoncontiguousSequence,
    #[error("session contains activity after its tombstone")]
    ActivityAfterTombstone,
    #[error("duplicate or misplaced session seed")]
    DuplicateOrMisplacedSeed,
    #[error("missing or invalid seed timestamp")]
    MissingOrInvalidSeedTimestamp,
    #[error("overlapping or duplicated execution start")]
    OverlappingOrDuplicateExecutionStart,
    #[error("seed info.id differs from its aggregate")]
    SeedIdentityMismatch,
    #[error("tool attempt belongs to a different assistant message")]
    ToolAttemptMessageMismatch,
    #[error("tool identity is duplicated or differs from its aggregate")]
    DuplicateOrMismatchedToolIdentity,
    #[error("nested tool admission has no pending parent or repeats an identity")]
    NestedAdmissionWithoutParentOrDuplicate,
}

impl EvidenceError {
    pub(super) fn decoded(source: impl Error + Send + Sync + 'static) -> Self {
        Self::Decode(Box::new(source))
    }

    /// Maps a stored identity that does not parse, naming its role.
    pub(super) fn identity(what: &'static str) -> impl FnOnce(grapt_types::IdError) -> Self {
        move |source| Self::Identity { what, source }
    }

    /// Maps a stored number that does not parse, naming its role.
    pub(super) fn number(what: &'static str) -> impl FnOnce(std::num::ParseIntError) -> Self {
        move |source| Self::Number { what, source }
    }
}
