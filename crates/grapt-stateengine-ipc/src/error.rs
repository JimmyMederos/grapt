// SPDX-License-Identifier: MIT OR Apache-2.0
use crate::wire::ErrorEnvelope;
use std::time::Duration;

/// Why a step of the IPC exchange failed. Each refusal names its own fact:
/// a bound, a schema, a mismatch with the verified endpoint, or the host's
/// own error envelope.
#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("the StateEngine connection failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("a frame announced zero bytes")]
    EmptyFrame,
    #[error("a frame announced {announced} bytes, over its {limit}-byte bound")]
    FrameTooLarge { announced: u32, limit: u32 },
    #[error("an outgoing frame of {length} bytes is empty or over its {limit}-byte bound")]
    OutgoingFrame { length: usize, limit: u32 },
    #[error("a frame nests deeper than {} levels", crate::MAX_JSON_DEPTH)]
    TooDeep,
    #[error("a frame repeats the key {0:?}")]
    DuplicateKey(String),
    #[error("a frame does not match its schema: {0}")]
    Malformed(#[source] FrameError),
    #[error("endpoint.json is unusable: {0}")]
    Endpoint(#[source] EndpointError),
    #[error("the owner credential is unusable: {0}")]
    Credential(#[source] CredentialError),
    #[error("the StateEngine binary is unusable: {0}")]
    Binary(String),
    #[error("the StateEngine binary is unusable: {operation}: {source}")]
    BinaryAccess {
        operation: String,
        #[source]
        source: std::io::Error,
    },
    #[error("the StateEngine binary is unusable: {operation}")]
    BinaryTask {
        operation: &'static str,
        #[source]
        source: tokio::task::JoinError,
    },
    #[error("the StateEngine binary does not match its pinned SHA-256")]
    BinaryMismatch,
    #[error("the connected server is not the endpoint's host: {0}")]
    PeerMismatch(String),
    #[cfg(target_os = "linux")]
    #[error("the connected server is not the endpoint's host: {} {entry} is unreadable", directory.display())]
    ProcessRead {
        directory: std::path::PathBuf,
        entry: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[cfg(windows)]
    #[error("the connected server is not the endpoint's host: {0}")]
    WindowsPeerRefused(#[source] se_windows_ipc_client::Error),
    #[cfg(windows)]
    #[error("the StateEngine connection failed: {0}")]
    WindowsPeerIo(#[source] se_windows_ipc_client::Error),
    #[error("the host's challenge does not match endpoint.json: {0}")]
    ChallengeMismatch(&'static str),
    #[error("the host's hello does not match the handshake: {0}")]
    HelloMismatch(&'static str),
    #[error("the handshake options are invalid: {0}")]
    Options(#[source] HandshakeOptionsError),
    #[error("the host's hello does not match the handshake: capability list")]
    HelloCapabilities(#[source] HandshakeOptionsError),
    #[error("the handshake did not finish within {0:?}")]
    Timeout(Duration),
    #[error("the subscription sent no frame within {0:?}; open a new subscription")]
    StreamTimeout(Duration),
    #[error("the host refused: {} ({})", .0.message, .0.code)]
    Refused(Box<ErrorEnvelope>),
    #[error("the response does not answer the request: {0}")]
    ResponseMismatch(&'static str),
    #[error("no request identity is left on this connection; open another")]
    RequestsExhausted,
    #[error("an earlier request on this connection failed mid-exchange; open another")]
    ConnectionBroken,
    #[error("the host does not offer {0}; it predates it or did not agree to it")]
    Unsupported(&'static str),
    #[error("the request is invalid: {0}")]
    Invalid(#[source] RequestError),
    #[error("the event stream has ended; subscribe again from its resume cursor")]
    StreamEnded,
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("an idempotency key is empty")]
    EmptyIdempotencyKey,
    #[error("an answer has schema {actual:?}, not {expected:?}")]
    AnswerSchema { actual: String, expected: String },
    #[error("a stream frame has schema {0:?}")]
    StreamSchema(String),
}

#[derive(Debug, thiserror::Error)]
pub enum EndpointError {
    #[error("{0}")]
    StateDirectory(#[from] StateDirError),
    #[error("schema {0} is not 1")]
    Schema(u32),
    #[error("API {}.{} is not version 1", .0.major, .0.minor)]
    Api(crate::wire::Version),
    #[error("package_version is empty or too long")]
    PackageVersionLength,
    #[error("{0}")]
    ProcessIdentity(&'static str),
    #[error("a Unix socket path is not in unix_bytes")]
    NonUnixSocketPath,
    #[error("{0}")]
    SocketPath(&'static str),
    #[error("the socket path names no file in a directory")]
    SocketPathWithoutLeaf,
    #[error("a Unix socket endpoint cannot be reached from this platform")]
    UnixSocketUnsupported,
    #[error("the local pipe name does not start with {0}")]
    LocalPipePrefix(&'static str),
    #[error("the local pipe name is not one valid segment within 1024 UTF-16 units")]
    InvalidLocalPipeSegment,
    #[error("the host does not listen on a Unix socket")]
    NoUnixSocket,
    #[error("the host does not listen on a named pipe")]
    NoNamedPipe,
}

#[derive(Debug, thiserror::Error)]
pub enum StateDirError {
    #[cfg(unix)]
    #[error("a Unix state directory needs a Unix principal")]
    NonUnixPrincipal,
    #[cfg(unix)]
    #[error("{name}: {source}")]
    UnixAccess {
        name: String,
        #[source]
        source: rustix::io::Errno,
    },
    #[cfg(unix)]
    #[error("{name}: {source}")]
    Read {
        name: String,
        #[source]
        source: std::io::Error,
    },
    #[cfg(unix)]
    #[error("{} is not a directory", .0.display())]
    NotDirectory(std::path::PathBuf),
    #[cfg(unix)]
    #[error("{0} is not a regular file")]
    NotRegularFile(String),
    #[cfg(unix)]
    #[error("{name} is larger than {max_bytes} bytes")]
    FileTooLarge { name: String, max_bytes: u64 },
    #[cfg(unix)]
    #[error("the socket entry is not a socket")]
    NotSocket,
    #[cfg(unix)]
    #[error("the socket belongs to another user")]
    ForeignSocketOwner,
    #[cfg(unix)]
    #[error("{0} belongs to another user")]
    ForeignOwner(String),
    #[cfg(unix)]
    #[error("{name} is not mode {expected:o}")]
    WrongMode {
        name: String,
        expected: rustix::fs::RawMode,
    },
    #[cfg(windows)]
    #[error("a Windows state directory needs a Windows principal")]
    NonWindowsPrincipal,
    #[cfg(windows)]
    #[error("{}: the principal {requested} is not this process's account {actual}", path.display())]
    PrincipalMismatch {
        path: std::path::PathBuf,
        requested: String,
        actual: String,
    },
    #[cfg(windows)]
    #[error("{name}: {source}")]
    WindowsAccess {
        name: String,
        #[source]
        source: se_windows_ipc_client::Error,
    },
    #[cfg(not(any(unix, windows)))]
    #[error("{}: owner-only access cannot be verified on this platform yet, so it is not trusted", .0.display())]
    OwnerVerificationUnsupported(std::path::PathBuf),
    #[cfg(not(any(unix, windows)))]
    #[error("{0}: no verified state directory")]
    NoVerifiedDirectory(String),
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("{0}")]
    StateDirectory(#[from] StateDirError),
    #[error("{} holds {actual} bytes, not {expected}", path.display())]
    WrongLength {
        path: std::path::PathBuf,
        actual: usize,
        expected: usize,
        #[source]
        source: std::array::TryFromSliceError,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum HandshakeOptionsError {
    #[error("maximum_reply_bytes must be 1..={}", crate::MAX_FRAME_BYTES)]
    ReplyBound,
    #[error("more than {0} capability names")]
    CapabilityCount(usize),
    #[error("capability name {0:?}")]
    InvalidCapabilityName(String),
}

#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("{0}")]
    Turn(#[from] crate::turn::PublishTurnError),
    #[error("an owner connection names the seat's agent and session")]
    OwnerTurnTargetMissing,
    #[error("an owner report names the seat's agent")]
    OwnerReportAgentMissing,
    #[error(
        "a subscription's batch bound is {0} bytes, under {minimum}",
        minimum = crate::MIN_BATCH_BYTES
    )]
    SubscriptionBatchTooSmall(u32),
}
