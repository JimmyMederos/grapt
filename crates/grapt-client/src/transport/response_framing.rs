/// Why the response body could not be decoded completely.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ResponseFramingError {
    #[error("the reply ended before its declared body")]
    TruncatedBody,
    #[error("{0}")]
    Chunk(#[from] ChunkError),
}

/// Why the chunk framing could not be read.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ChunkError {
    #[error("malformed chunked body: a chunk framing line exceeded its bound")]
    LineTooLong,
    #[error("malformed chunked body: a chunk size was not hexadecimal")]
    InvalidSize,
    #[error("malformed chunked body: a chunk size exceeded this platform's range")]
    SizeOutOfRange(#[source] std::num::ParseIntError),
    #[error("malformed chunked body: a chunk ran past its declared size")]
    SizeMismatch,
    #[error("malformed chunked body: chunk framing out of order")]
    OutOfOrder,
    #[error("malformed chunked body: a chunk framing line ended in a bare LF, not CRLF")]
    BareLineFeed,
    #[error("malformed chunked body: the trailer exceeded its bound")]
    TrailerTooLarge,
}
