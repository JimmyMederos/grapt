//! How a response body is delimited, and its decoding to body bytes alone.
//!
//! Every reader of a reply — a blocking call, an incremental read, the event
//! subscription and a command-line exchange — takes its body through one of
//! these, so chunk framing never reaches a decoder above this layer.

use super::chunked::Chunked;
use super::{HeadRead, ResponseFramingError};

#[derive(Debug)]
pub(super) enum Framing {
    /// This many bytes are still to come.
    Length(usize),
    Chunked(Chunked),
    /// The body ends when the server closes the connection; `true` once it has.
    Close(bool),
}

impl Framing {
    /// The framing `head` declares. The head parser has already refused
    /// the ambiguous and undecodable combinations.
    pub(super) fn for_head(head: &HeadRead) -> Self {
        if super::bodyless(head.status) {
            Self::Length(0)
        } else if head.chunked {
            Self::Chunked(Chunked::new())
        } else {
            head.content_length.map_or(Self::Close(false), Self::Length)
        }
    }

    /// Whether the whole body has arrived.
    pub(super) fn ended(&self) -> bool {
        match self {
            Self::Length(left) => *left == 0,
            Self::Chunked(chunked) => chunked.done(),
            Self::Close(closed) => *closed,
        }
    }

    /// Decode bytes the socket delivered, appending body bytes to `body`.
    /// Bytes past the end of the body are ignored: every request closes
    /// its connection after one response.
    pub(super) fn decode(
        &mut self,
        bytes: &[u8],
        body: &mut Vec<u8>,
    ) -> Result<(), ResponseFramingError> {
        match self {
            Self::Length(left) => {
                let take = (*left).min(bytes.len());
                body.extend_from_slice(&bytes[..take]);
                *left -= take;
                Ok(())
            }
            Self::Chunked(chunked) => Ok(chunked.push(bytes, body)?),
            Self::Close(false) => {
                body.extend_from_slice(bytes);
                Ok(())
            }
            Self::Close(true) => Ok(()),
        }
    }

    /// The server closed the connection: the end of a close-delimited
    /// body, and a truncated one anywhere else.
    pub(super) fn close(&mut self) -> Result<(), ResponseFramingError> {
        match self {
            Self::Close(closed) => {
                *closed = true;
                Ok(())
            }
            Self::Length(0) => Ok(()),
            Self::Chunked(chunked) if chunked.done() => Ok(()),
            Self::Length(_) | Self::Chunked(_) => Err(ResponseFramingError::TruncatedBody),
        }
    }
}
