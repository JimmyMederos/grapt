//! Cancellable socket I/O over the shared HTTP framing.
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;

use super::{Endpoint, ReplyHead, ReplyReader, TransportFailure, TransportStage};
use crate::transport::{TransportError, WireRequest};

#[derive(Debug, Clone, Copy)]
pub enum ReplyAllowance {
    Total(Duration),
    Idle(Duration),
}

pub struct RequestTarget<'a> {
    pub target: &'a str,
    pub name: String,
    pub headers: &'a [(&'a str, String)],
    pub accept: &'a str,
    pub allowance: ReplyAllowance,
}

impl std::fmt::Debug for RequestTarget<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RequestTarget")
            .field("name", &self.name)
            .field("allowance", &self.allowance)
            .finish_non_exhaustive()
    }
}

impl Endpoint {
    /// Connect and read the response head. Dropping the future closes the socket.
    pub async fn open(
        &self,
        request: &WireRequest,
        options: RequestTarget<'_>,
    ) -> Result<(ReplyHead, AsyncReply), TransportFailure> {
        let duration = match options.allowance {
            ReplyAllowance::Total(duration) | ReplyAllowance::Idle(duration) => duration,
        };
        let deadline = Instant::now() + duration;
        let address = self.address();
        let socket = match tokio::time::timeout_at(deadline, TcpStream::connect(address)).await {
            Ok(Ok(socket)) => socket,
            Ok(Err(error)) => {
                let reason = format!("connect {address}: {error}");
                return Err(failed(
                    options.name,
                    TransportStage::Connect,
                    TransportError::Unavailable { reason },
                ));
            }
            Err(_) => return Err(timed_out(options.name, false)),
        };
        let mut reply = AsyncReply {
            socket,
            reader: ReplyReader::new(),
            name: options.name,
            deadline,
            allowance: options.allowance,
        };
        let bytes = self.request_bytes(request, options.target, options.headers, options.accept);
        match tokio::time::timeout_at(deadline, reply.socket.write_all(&bytes)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let error = TransportError::Io {
                    reason: format!("write request: {error}"),
                };
                return Err(failed(reply.name, TransportStage::Other, error));
            }
            Err(_) => return Err(timed_out(reply.name, false)),
        }
        loop {
            if let Some(head) = reply.reader.head() {
                if let ReplyAllowance::Idle(idle) = reply.allowance {
                    reply.deadline = Instant::now() + idle;
                }
                return Ok((head.clone(), reply));
            }
            reply.read(deadline).await?;
        }
    }
}

/// One reply's socket and decoder.
#[derive(Debug)]
pub struct AsyncReply {
    socket: TcpStream,
    reader: ReplyReader,
    /// The request, for naming its failure.
    name: String,
    deadline: Instant,
    allowance: ReplyAllowance,
}

impl AsyncReply {
    /// Read once, before `deadline`, into the decoder.
    async fn read(&mut self, deadline: Instant) -> Result<(), TransportFailure> {
        let mut chunk = [0_u8; 8_192];
        let read = tokio::time::timeout_at(deadline, self.socket.read(&mut chunk)).await;
        let decoded = match read {
            Ok(Ok(0)) => self.reader.close(),
            Ok(Ok(count)) => self.reader.push(&chunk[..count]),
            Ok(Err(error)) => Err(TransportError::AfterSend {
                reason: format!("read reply: {error}"),
            }),
            Err(_) => return Err(timed_out(self.name.clone(), true)),
        };
        decoded.map_err(|error| failed(self.name.clone(), TransportStage::Other, error))
    }

    /// Read decoded bytes within the reply's total or idle allowance.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportFailure> {
        loop {
            let bytes = self.reader.take_body();
            if !bytes.is_empty() {
                if let ReplyAllowance::Idle(idle) = self.allowance {
                    self.deadline = Instant::now() + idle;
                }
                return Ok(Some(bytes));
            }
            if self.reader.ended() {
                return Ok(None);
            }
            self.read(self.deadline).await?;
        }
    }
}

/// The allowance passed; once the request was `sent`, the server may have
/// acted on it.
fn timed_out(name: String, sent: bool) -> TransportFailure {
    let reason = "no complete reply arrived within the request's allowance".to_owned();
    let error = if sent {
        TransportError::AfterSend { reason }
    } else {
        TransportError::Unavailable { reason }
    };
    failed(name, TransportStage::TimedOut, error)
}

fn failed(name: String, stage: TransportStage, error: TransportError) -> TransportFailure {
    TransportFailure::new(name, stage, error)
}
