//! A service in this process, reached with no socket.
//!
//! Every step is awaited, with no thread of its own. A request is handed to
//! the host when its future is first polled, and dropping the future aborts
//! the route, so the call's allowance bounds it; a refusal is read under the
//! error-body bound and keeps its status even when its body cannot be read.
//! Opening a stream is awaited the same way: dropped while the host waits for
//! an ended stream's release, it never reaches the route, and dropped later,
//! its route is released before any later open proceeds. An open stream's
//! idle allowance counts from its last chunk, never from the last read; once
//! it passes, the stream is dropped, which releases what it held.
use std::num::NonZeroUsize;
use std::time::Duration;

use grapt_api::{
    LocalError, LocalHost, LocalOpen, LocalReply, LocalRequest, LocalStream, ReplyBounds,
    StreamRead,
};
use grapt_client_transport::http::BasicCredential;
use grapt_client_transport::transport::WireRequest;
use reqwest::StatusCode;
use tokio::time::Instant;

use super::{ApiClientError, MAX_ERROR_BODY_BYTES};

/// Unread stream chunks the host holds before the route waits.
const STREAM_CHUNKS: usize = 64;

/// One host in this process, and the credential every request carries.
#[derive(Clone)]
pub(super) struct InProcess {
    host: LocalHost,
    credential: BasicCredential,
    /// A request's allowance when its call sets none.
    request: Duration,
    /// The longest an open event stream may stay silent.
    idle: Duration,
}

impl InProcess {
    pub(super) fn new(
        host: LocalHost,
        credential: BasicCredential,
        request: Duration,
        idle: Duration,
    ) -> Self {
        Self {
            host,
            credential,
            request,
            idle,
        }
    }

    pub(super) fn request_allowance(&self) -> Duration {
        self.request
    }

    /// `request` as the host receives it: the contract's method, target and
    /// body, this client's credential, `accept`, and the call's own headers.
    pub(super) fn request(
        &self,
        request: &WireRequest,
        headers: &[(&'static str, String)],
        accept: &str,
    ) -> LocalRequest {
        let local = LocalRequest::new(request.operation().method().as_str(), request.target());
        let mut local = self.credential.authorize(local).header("Accept", accept);
        for (name, value) in headers {
            local = local.header(name, value.clone());
        }
        match request.body() {
            Some(body) => local
                .header("Content-Type", "application/json")
                .body(body.to_vec()),
            None => local,
        }
    }

    /// Serve `request` within `allowance`, reading at most `bound` bytes of
    /// a success and at most the error-body bound of a refusal. A refusal
    /// whose body is too large or unreadable is still that refusal.
    pub(super) async fn exchange(
        &self,
        request: LocalRequest,
        bound: usize,
        allowance: Duration,
    ) -> Result<LocalReply, ApiClientError> {
        let bounds = ReplyBounds {
            success: bound,
            refusal: bound.min(MAX_ERROR_BODY_BYTES),
        };
        self.host
            .send(request, bounds, allowance)
            .await
            .map_err(refused)
    }

    /// Open the event stream `request` names. Its status arrives within
    /// `allowance`; a refusing status is reported as one.
    pub(super) async fn subscribe(
        &self,
        request: LocalRequest,
        allowance: Duration,
    ) -> Result<LocalEvents, ApiClientError> {
        let capacity = NonZeroUsize::new(STREAM_CHUNKS).unwrap_or(NonZeroUsize::MIN);
        let stream = match tokio::time::timeout(allowance, self.host.open(request, capacity)).await
        {
            Ok(Ok(LocalOpen::Stream(stream))) => stream,
            Ok(Ok(LocalOpen::Refused(status))) => return Err(status_error(status)),
            Ok(Err(error)) => return Err(refused(error)),
            Err(_) => return Err(ApiClientError::Local(LocalError::TimedOut)),
        };
        Ok(LocalEvents {
            stream: Some(stream),
            idle: self.idle,
            last_chunk: Instant::now(),
        })
    }
}

/// An open event stream. Dropping it ends the route's stream.
#[derive(Debug)]
pub(crate) struct LocalEvents {
    /// `None` once the stream ended, failed or went silent too long.
    stream: Option<LocalStream>,
    idle: Duration,
    last_chunk: Instant,
}

impl LocalEvents {
    /// The `Content-Type` the route answered with.
    pub(super) fn content_type(&self) -> Option<&str> {
        self.stream.as_ref().and_then(LocalStream::content_type)
    }

    /// The next chunk, or `None` once the stream ended. A stream silent past
    /// its idle allowance, counted from its last chunk, is dropped at once,
    /// so it holds nothing a new subscription needs.
    pub(super) async fn next(&mut self) -> Result<Option<Vec<u8>>, ApiClientError> {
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
                Err(ApiClientError::Local(LocalError::Failed(reason)))
            }
            Err(_) => {
                self.stream = None;
                Err(ApiClientError::Local(LocalError::TimedOut))
            }
        }
    }
}

fn status_error(status: u16) -> ApiClientError {
    match StatusCode::from_u16(status) {
        Ok(status) => ApiClientError::Status(status),
        Err(_) => ApiClientError::Decode,
    }
}

/// A refusal past its bound or unreadable is still the refusal; a success
/// past its bound is a response too large to read.
fn refused(error: LocalError) -> ApiClientError {
    match error {
        LocalError::RefusalUnread { status, .. } => status_error(status),
        LocalError::TooLarge { status, .. } if !(200..300).contains(&status) => {
            status_error(status)
        }
        LocalError::TooLarge { bound, .. } => ApiClientError::ResponseTooLarge { maximum: bound },
        other => ApiClientError::Local(other),
    }
}

#[cfg(test)]
mod tests;
