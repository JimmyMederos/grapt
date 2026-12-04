//! A service on this machine, reached over its published loopback endpoint.
//!
//! Each request gets its own socket. The client transport frames the request
//! and decodes the reply; this side connects, writes and reads on the
//! runtime, so every wait ends when the socket is ready or its allowance
//! passes, and dropping a request or stream closes its socket at once.
use std::time::Duration;

use grapt_client_transport::http::{BasicCredential, Endpoint, ReplyHead, ReplyReader};
use grapt_client_transport::transport::{TransportError, WireRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;

use super::{ApiClientError, ClientEndpoint};
use crate::failure::{TransportFailure, TransportStage};

/// One loopback endpoint and the allowances its requests run under.
#[derive(Debug, Clone)]
pub(super) struct Loopback {
    endpoint: Endpoint,
    /// The endpoint as published: request targets resolve under it.
    root: ClientEndpoint,
    authenticated: bool,
    /// A request's allowance when its call sets none.
    request: Duration,
    /// The longest an open event stream may stay silent.
    idle: Duration,
}

impl Loopback {
    pub(super) fn new(
        endpoint: &ClientEndpoint,
        credential: Option<(&str, &str)>,
        request: Duration,
        idle: Duration,
    ) -> Result<Self, ApiClientError> {
        let credential = credential
            .map(|(username, secret)| BasicCredential::new(username, secret))
            .transpose()
            .map_err(|error| ApiClientError::Build(error.to_string()))?;
        let authenticated = credential.is_some();
        Ok(Self {
            endpoint: Endpoint::new(endpoint.socket()?, credential),
            root: endpoint.clone(),
            authenticated,
            request,
            idle,
        })
    }

    pub(super) fn authenticated(&self) -> bool {
        self.authenticated
    }

    pub(super) fn request_allowance(&self) -> Duration {
        self.request
    }

    /// Send `request` and read its head within `allowance`, which also
    /// bounds reading the body.
    pub(super) async fn send(
        &self,
        request: &WireRequest,
        headers: &[(&'static str, String)],
        allowance: Duration,
    ) -> Result<(ReplyHead, Body), ApiClientError> {
        let deadline = Instant::now() + allowance;
        let (head, reply) = self
            .open(request, headers, "application/json", deadline)
            .await?;
        Ok((head, Body { reply, deadline }))
    }

    /// Open the event stream `request` names. Its head must arrive within
    /// the idle allowance.
    pub(super) async fn subscribe(
        &self,
        request: &WireRequest,
        headers: &[(&'static str, String)],
    ) -> Result<(ReplyHead, Events), ApiClientError> {
        let deadline = Instant::now() + self.idle;
        let (head, reply) = self
            .open(request, headers, "text/event-stream", deadline)
            .await?;
        Ok((
            head,
            Events {
                reply,
                idle: self.idle,
                deadline: Instant::now() + self.idle,
            },
        ))
    }

    async fn open(
        &self,
        request: &WireRequest,
        headers: &[(&'static str, String)],
        accept: &str,
        deadline: Instant,
    ) -> Result<(ReplyHead, Reply), ApiClientError> {
        let url = self.root.locate(request)?;
        let name = format!("{} {url}", request.operation().method().as_str());
        let target = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        let address = self.endpoint.address();
        let socket = match tokio::time::timeout_at(deadline, TcpStream::connect(address)).await {
            Ok(Ok(socket)) => socket,
            Ok(Err(error)) => {
                let reason = format!("connect {address}: {error}");
                return Err(failed(
                    name,
                    TransportStage::Connect,
                    TransportError::Unavailable { reason },
                ));
            }
            Err(_) => return Err(timed_out(name, false)),
        };
        let mut reply = Reply {
            socket,
            reader: ReplyReader::new(),
            name,
        };
        let bytes = self
            .endpoint
            .request_bytes(request, &target, headers, accept);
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
                return Ok((head.clone(), reply));
            }
            reply.read(deadline).await?;
        }
    }
}

/// One reply's socket and decoder.
#[derive(Debug)]
struct Reply {
    socket: TcpStream,
    reader: ReplyReader,
    /// The request, for naming its failure.
    name: String,
}

impl Reply {
    /// Read once, before `deadline`, into the decoder.
    async fn read(&mut self, deadline: Instant) -> Result<(), ApiClientError> {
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

    /// The next body bytes, or `None` once the body ended, all before
    /// `deadline`.
    async fn chunk(&mut self, deadline: Instant) -> Result<Option<Vec<u8>>, ApiClientError> {
        loop {
            let bytes = self.reader.take_body();
            if !bytes.is_empty() {
                return Ok(Some(bytes));
            }
            if self.reader.ended() {
                return Ok(None);
            }
            self.read(deadline).await?;
        }
    }
}

/// A reply's body, read within the request's allowance.
#[derive(Debug)]
pub(super) struct Body {
    reply: Reply,
    deadline: Instant,
}

impl Body {
    pub(super) async fn chunk(&mut self) -> Result<Option<Vec<u8>>, ApiClientError> {
        self.reply.chunk(self.deadline).await
    }
}

/// An open event stream. Dropping it closes its socket.
#[derive(Debug)]
pub(crate) struct Events {
    reply: Reply,
    idle: Duration,
    /// When the stream counts as silent. Only arriving bytes move it, so a
    /// caller that abandons and reissues reads still sees the silence end.
    deadline: Instant,
}

impl Events {
    /// The next bytes, within the idle allowance of the last that arrived.
    pub(super) async fn next(&mut self) -> Result<Option<Vec<u8>>, ApiClientError> {
        let bytes = self.reply.chunk(self.deadline).await?;
        if bytes.is_some() {
            self.deadline = Instant::now() + self.idle;
        }
        Ok(bytes)
    }
}

/// The allowance passed; once the request was `sent`, the server may have
/// acted on it.
fn timed_out(name: String, sent: bool) -> ApiClientError {
    let reason = "no complete reply arrived within the request's allowance".to_owned();
    let error = if sent {
        TransportError::AfterSend { reason }
    } else {
        TransportError::Unavailable { reason }
    };
    failed(name, TransportStage::TimedOut, error)
}

fn failed(name: String, stage: TransportStage, error: TransportError) -> ApiClientError {
    ApiClientError::Transport(TransportFailure::new(name, stage, error))
}

#[cfg(test)]
mod tests;
