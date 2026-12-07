#[derive(Debug, thiserror::Error)]
pub enum MailboxRecordError {
    #[error("{name} length is truncated")]
    TruncatedLength { name: &'static str },
    #[error("{name} is truncated")]
    TruncatedField { name: &'static str },
    #[error("{name} is not UTF-8: {source}")]
    Utf8 {
        name: &'static str,
        source: std::str::Utf8Error,
    },
    #[error("{name} marker is missing")]
    MissingMarker { name: &'static str },
    #[error("{count} trailing byte(s) after the record")]
    TrailingBytes { count: usize },
    #[error("supersedes marker {value} is not 0 or 1")]
    InvalidSupersedesMarker { value: u8 },
    #[error("bad message kind {kind:?}")]
    InvalidKind { kind: String },
    #[error("{0}")]
    Identity(#[from] grapt_types::MailboxIdentityError),
    #[error("{0}")]
    RemoteIdentity(#[from] grapt_types::remote_mail::IdentityError),
    #[error("{0}")]
    Message(#[from] grapt_types::MailboxError),
    #[error("{field} is empty")]
    EmptyIdentity {
        field: &'static str,
        #[source]
        cause: grapt_types::MailboxIdentityError,
    },
    #[error("{field} is {bytes} UTF-8 bytes, above the {max}-byte bound; the stored row is refused, never truncated")]
    IdentityBound {
        field: &'static str,
        bytes: usize,
        max: usize,
        #[source]
        cause: grapt_types::MailboxIdentityError,
    },
    #[error("{0}")]
    IndexedRow(String),
    #[error("record does not begin with the canonical mailbox tag")]
    InvalidLocalTag,
    #[error("protocol version is empty")]
    EmptyProtocol,
    #[error("source cursor is empty")]
    EmptySourceCursor,
    #[error("unknown remote edge marker")]
    UnknownRemoteEdge,
    #[error("unsupported or oversized remote mailbox record")]
    RemoteRecordBoundOrTag,
    #[error("remote body must use the canonical legacy tag")]
    NonCanonicalLocalBody,
    #[error("unsupported stored remote protocol")]
    UnsupportedProtocol,
    #[error("remote scope or original cursor disagrees with local record")]
    MismatchedScope,
    #[error("remote identity or immutable digest disagrees with its record")]
    MismatchedDigest,
    #[error("remote ACK identity disagrees with local admission")]
    MismatchedAdmission,
    #[error("secondary projection lacks primary delivery proof")]
    MissingPrimaryWitness,
    #[error("zero remote admission")]
    ZeroRemoteAdmission,
    #[error("unknown archive reason")]
    UnknownArchiveReason,
    #[error("unknown remote attention")]
    UnknownAttention,
    #[error("unknown primary delivery marker")]
    UnknownPrimaryMarker,
    #[error("unknown remote projection")]
    UnknownProjection,
    #[error("remote reference count exceeds its record")]
    ReferenceCount,
    #[error("empty remote reference")]
    EmptyReference,
    #[error("invalid remote supersession edge")]
    InvalidSupersession,
}
