//! Async requests and advisory streams on the shared local host boundary.
use std::time::Duration;

use grapt_api::{
    LocalError, LocalHost, LocalOpen, LocalReply, LocalRequest, LocalStream, ReplyBounds,
    StreamRead,
};
use tokio::time::Instant;

use super::{local_request, BasicCredential, WireRequest, STREAM_CHUNKS};
use std::num::NonZeroUsize;

/// One host in this process, and the credential every request carries.
#[derive(Debug, Clone)]
pub struct AsyncLocal {
    host: LocalHost,
    credential: BasicCredential,
    /// The longest an open event stream may stay silent.
    idle: Duration,
}

impl AsyncLocal {
    pub fn new(host: LocalHost, credential: BasicCredential, idle: Duration) -> Self {
        Self {
            host,
            credential,
            idle,
        }
    }

    /// Why the host stopped serving this client's work, once it has.
    pub fn ended(&self) -> Option<String> {
        self.host.ended()
    }

    /// `request` as the host receives it: the contract's method, target and
    /// body, this client's credential, `accept`, and the call's own headers.
    fn request(
        &self,
        request: &WireRequest,
        headers: &[(&str, String)],
        accept: &str,
    ) -> LocalRequest {
        let named = super::outgoing::request_headers(
            Some(self.credential.header_value()),
            accept,
            headers,
            request.body().is_some(),
        );
        local_request(
            request.operation().method(),
            request.target(),
            &named,
            request.body(),
        )
    }

    /// Serve `request` within `allowance`, applying its success and refusal bounds. A refusal
    /// whose body is too large or unreadable is still that refusal.
    pub async fn exchange(
        &self,
        request: &WireRequest,
        headers: &[(&str, String)],
        bounds: ReplyBounds,
        allowance: Duration,
    ) -> Result<LocalReply, LocalError> {
        let request = self.request(request, headers, "application/json");
        self.host.send(request, bounds, allowance).await
    }

    /// Open the event stream `request` names. Its status arrives within
    /// `allowance`; a refusing status is reported as one.
    pub async fn subscribe(
        &self,
        request: &WireRequest,
        headers: &[(&str, String)],
        allowance: Duration,
    ) -> Result<LocalSubscription, LocalError> {
        let request = self.request(request, headers, "text/event-stream");
        let capacity = NonZeroUsize::new(STREAM_CHUNKS).unwrap_or(NonZeroUsize::MIN);
        let stream = match tokio::time::timeout(allowance, self.host.open(request, capacity)).await
        {
            Ok(Ok(LocalOpen::Stream(stream))) => stream,
            Ok(Ok(LocalOpen::Refused(status))) => return Ok(LocalSubscription::Refused(status)),
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(LocalError::TimedOut),
        };
        Ok(LocalSubscription::Opened(LocalEvents {
            stream: Some(stream),
            idle: self.idle,
            last_chunk: Instant::now(),
        }))
    }
}

#[derive(Debug)]
pub enum LocalSubscription {
    Opened(LocalEvents),
    Refused(u16),
}

/// An open event stream. Dropping it ends the route's stream.
#[derive(Debug)]
pub struct LocalEvents {
    /// `None` once the stream ended, failed or went silent too long.
    stream: Option<LocalStream>,
    idle: Duration,
    last_chunk: Instant,
}

impl LocalEvents {
    /// The `Content-Type` the route answered with.
    pub fn content_type(&self) -> Option<&str> {
        self.stream.as_ref().and_then(LocalStream::content_type)
    }

    /// The next chunk, or `None` once the stream ended. A stream silent past
    /// its idle allowance, counted from its last chunk, is dropped at once,
    /// so it holds nothing a new subscription needs.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>, LocalError> {
        let Some(stream) = self.stream.as_mut() else {
            return Ok(None);
        };
        let left = self.idle.saturating_sub(self.last_chunk.elapsed());
        let read = tokio::time::timeout(left, stream.next()).await;
        match read {
            Ok(StreamRead::Chunk(chunk)) => {
                self.last_chunk = Instant::now();
                Ok(Some(chunk))
            }
            Ok(StreamRead::Idle) => Ok(Some(Vec::new())),
            Ok(StreamRead::Ended) => {
                self.stream = None;
                Ok(None)
            }
            Ok(StreamRead::Failed(reason)) => {
                self.stream = None;
                Err(LocalError::StreamFailed(Box::new(reason)))
            }
            Err(_) => {
                self.stream = None;
                Err(LocalError::TimedOut)
            }
        }
    }
}
