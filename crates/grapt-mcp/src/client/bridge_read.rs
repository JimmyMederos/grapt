//! Ordered messages from the HTTP bridge to the local MCP channel.
use crate::RequestId;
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

impl From<Vec<u8>> for Inbound {
    fn from(mut frame: Vec<u8>) -> Self {
        frame.push(b'\n');
        Self::Frame(frame)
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
