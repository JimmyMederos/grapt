//! Ordered messages from the HTTP bridge to the local MCP channel.
use crate::{client::HttpError, RequestId};
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::mpsc;

pub(super) type Failure = Arc<Mutex<Option<String>>>;

#[derive(Debug, thiserror::Error)]
#[error("MCP credential storage is unavailable; retry the request")]
pub(crate) struct CredentialStorageRefusal(pub(crate) RequestId);

pub(super) enum Inbound {
    Frame(Vec<u8>),
    CredentialStorageRefusal(RequestId),
}

impl Inbound {
    /// Normalize a frame whose JSON syntax was already validated by the caller.
    pub(super) fn from_validated_json(mut frame: Vec<u8>) -> Self {
        // HTTP and SSE transport complete JSON messages. Interior literal
        // newlines are JSON whitespace, but the local adapter uses them as
        // record separators. Reuse a trailing newline when there is one.
        if frame.last() != Some(&b'\n') {
            frame.push(b'\n');
        }
        let body_len = frame.len() - 1;
        for byte in &mut frame[..body_len] {
            if *byte == b'\n' {
                *byte = b' ';
            }
        }
        Self::Frame(frame)
    }
}

impl TryFrom<Vec<u8>> for Inbound {
    type Error = HttpError;

    fn try_from(frame: Vec<u8>) -> Result<Self, Self::Error> {
        let body = frame.strip_suffix(b"\n").unwrap_or(&frame);
        if body.contains(&b'\n') {
            // A newline inside a string is invalid, and replacing it with
            // a space before validation would silently accept that frame.
            serde_json::from_slice::<serde::de::IgnoredAny>(body)
                .map_err(|_| HttpError::Protocol)?;
        }
        Ok(Self::from_validated_json(frame))
    }
}

pub struct RemoteRead {
    inbound: mpsc::Receiver<Inbound>,
    frame: Vec<u8>,
    offset: usize,
    failure: Failure,
}

impl RemoteRead {
    pub(super) fn new(inbound: mpsc::Receiver<Inbound>, failure: Failure) -> Self {
        Self {
            inbound,
            frame: Vec::new(),
            offset: 0,
            failure,
        }
    }
}

impl std::fmt::Debug for RemoteRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteRead").finish_non_exhaustive()
    }
}

impl AsyncRead for RemoteRead {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buffer.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.frame.is_empty() {
            self.frame = match ready!(self.inbound.poll_recv(cx)) {
                Some(Inbound::Frame(frame)) => frame,
                Some(Inbound::CredentialStorageRefusal(id)) => {
                    // Only the local bridge can produce this typed refusal.
                    return Poll::Ready(Err(io::Error::other(CredentialStorageRefusal(id))));
                }
                None => {
                    let failure = self
                        .failure
                        .lock()
                        .map_err(|_| io::Error::other("MCP transport state unavailable"))?;
                    return Poll::Ready(
                        failure
                            .as_ref()
                            .map_or(Ok(()), |message| Err(io::Error::other(message.clone()))),
                    );
                }
            };
        }
        let available = &self.frame[self.offset..];
        let copied = available.len().min(buffer.remaining());
        buffer.put_slice(&available[..copied]);
        self.offset += copied;
        if self.offset == self.frame.len() {
            self.frame.clear();
            self.offset = 0;
        }
        Poll::Ready(Ok(()))
    }
}
