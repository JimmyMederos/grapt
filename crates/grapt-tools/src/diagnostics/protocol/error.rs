//! Error taxonomy for bounded JSON-RPC LSP framing and exchanges.
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("LSP request was cancelled")]
    Cancelled,
    #[error("LSP request timed out")]
    TimedOut,
    #[error("LSP result exceeds the 64 KiB output limit")]
    OutputBound,
    #[error("{0}")]
    Server(#[source] ProtocolError),
}

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("LSP reader closed")]
    ReaderClosed,
    #[error("LSP request identity exhausted")]
    RequestIdExhausted,
    #[error("LSP workspace root must be an absolute directory path")]
    InvalidRoot,
    #[error("LSP initialize result must contain a capabilities object")]
    CapabilitiesNotObject,
    #[error("LSP shutdown result must be null")]
    ShutdownResultNotNull,
    #[error("LSP diagnostics are missing for an open document")]
    DiagnosticsMissing,
    #[error("LSP document path must be UTF-8")]
    DocumentPathNotUtf8,
    #[error("outgoing LSP message exceeds 1 MiB")]
    OutgoingMessageBound,
    #[error("LSP input exceeds 512 frames")]
    FrameCountBound,
    #[error("LSP header exceeds 4096 bytes or input exceeds 4 MiB")]
    HeaderOrInputBound,
    #[error("LSP body is empty, exceeds 1 MiB, or input exceeds 4 MiB")]
    BodyEmptyOrOverBudget,
    #[error("LSP header field is missing a colon")]
    HeaderWithoutColon,
    #[error("invalid LSP header field")]
    InvalidHeaderField,
    #[error("duplicate or invalid LSP Content-Length")]
    DuplicateOrInvalidLength,
    #[error("invalid LSP Content-Type parameter")]
    ContentTypeParameterWithoutEquals,
    #[error("LSP Content-Type must use UTF-8")]
    UnsupportedCharset,
    #[error("LSP header is missing Content-Length")]
    MissingLength,
    #[error("LSP message must be an object")]
    EnvelopeNotObject,
    #[error("LSP message must use JSON-RPC 2.0")]
    UnsupportedJsonRpcVersion,
    #[error("LSP message ID must be a string or integer")]
    InvalidMessageId,
    #[error("malformed LSP request or notification")]
    InvalidRequestOrNotification,
    #[error("malformed LSP response")]
    InvalidResponse,
    #[error("malformed LSP error response")]
    InvalidErrorResponse,
    #[error("unexpected LSP response ID")]
    UnexpectedResponseId,
    #[error("LSP configuration request must contain an items array")]
    ConfigurationItemsNotArray,
    #[error("LSP configuration request has invalid items or exceeds 32 items")]
    ConfigurationItemsInvalidOrOverBound,
    #[error("LSP diagnostics are missing params")]
    DiagnosticsParamsMissing,
    #[error("LSP diagnostics URI must be a string")]
    DiagnosticsUriNotString,
    #[error("LSP diagnostics version must be an i32 when present")]
    VersionNotI32,
    #[error("LSP diagnostics must be an array")]
    DiagnosticsNotArray,
    #[error("LSP diagnostics exceed 128 items per document")]
    DiagnosticsItemBound,
    #[error("LSP diagnostic message must be a string")]
    DiagnosticMessageNotString,
    #[error("LSP diagnostic severity must be between 1 and 4")]
    SeverityOutOfRange,
    #[error("LSP diagnostic range ends before it starts")]
    ReversedRange,
    #[error("LSP diagnostic range is missing a position")]
    MissingPosition,
    #[error("LSP diagnostic position must contain unsigned 31-bit line and character")]
    InvalidPosition,
    #[error("{0}")]
    Encode(#[source] serde_json::Error),
    #[error("invalid LSP JSON: {0}")]
    InvalidJson(#[source] serde_json::Error),
    #[error("invalid LSP header: {0}")]
    InvalidHeaderUtf8(#[source] std::str::Utf8Error),
    #[error("invalid LSP length: {0}")]
    InvalidLength(#[source] std::num::ParseIntError),
    #[error("invalid LSP diagnostics URI: {0}")]
    InvalidDiagnosticsUri(#[source] url::ParseError),
    #[error("LSP frame write timed out")]
    WriteTimeout(#[source] tokio::time::error::Elapsed),
    #[error("write LSP frame: {0}")]
    FrameWrite(#[source] std::io::Error),
    #[error("flush LSP input: {0}")]
    InputFlush(#[source] std::io::Error),
    #[error("read LSP header: {0}")]
    HeaderRead(#[source] std::io::Error),
    #[error("read LSP body: {0}")]
    BodyRead(#[source] std::io::Error),
    #[error("LSP diagnostics exchange is incomplete: {0}")]
    IncompleteExchange(#[source] Box<ProtocolError>),
    #[error("LSP request {id} failed with code {code}")]
    RequestFailed { id: i64, code: Value },
}
