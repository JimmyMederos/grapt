//! HTTP SSE stream body and frame encoding helpers.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, Response, StatusCode};
use axum::response::IntoResponse;
use hyper::body::Frame;
use tokio::sync::mpsc;

use crate::event_stream::limits::{SseError, SseLimits};
use crate::window_lease::WindowClaim;
use crate::wire::events::DogfoodEvent;
use crate::wire::{encode_page, WireLimitValues, WireLimits, WIRE_PRODUCTION_LIMITS};

use super::approvals::ApprovalDrop;

pub(super) struct SseBody {
    pub(super) approval_changes: Option<ApprovalDrop>,
    pub(super) receiver: mpsc::Receiver<Bytes>,
    pub(super) overflowed: Arc<AtomicBool>,
    pub(super) terminated: bool,
    /// The window this stream is, when it named a Session. Dropping the body is
    /// what tells the service the window is gone, so the value is held for its
    /// `Drop` and never read.
    pub(super) _windows: Vec<WindowClaim>,
}

impl Drop for SseBody {
    fn drop(&mut self) {
        if let Some(approval) = &self.approval_changes {
            let mut registry = match approval.subscribers.lock() {
                Ok(held) => held,
                Err(poisoned) => poisoned.into_inner(),
            };
            self.receiver.close();
            registry.refresh();
            approval.changes.send_replace(());
        } else {
            self.receiver.close();
        }
    }
}

impl core::fmt::Debug for SseBody {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("SseBody")
            .field("overflowed", &self.overflowed.load(Ordering::Acquire))
            .field("terminated", &self.terminated)
            .finish()
    }
}

impl hyper::body::Body for SseBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.terminated {
            return Poll::Ready(None);
        }
        if this.overflowed.load(Ordering::Acquire) {
            this.terminated = true;
            this.receiver.close();
            return Poll::Ready(Some(Err(io::Error::other(
                "bounded SSE subscriber overflowed",
            ))));
        }
        match this.receiver.poll_recv(context) {
            Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(None) => {
                this.terminated = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[derive(serde::Serialize)]
pub(super) struct ScopedEvent<'a> {
    #[serde(flatten)]
    pub(super) event: &'a DogfoodEvent,
    pub(super) location: ScopedLocation<'a>,
}

#[derive(serde::Serialize)]
pub(super) struct ScopedLocation<'a> {
    pub(super) directory: &'a str,
    #[serde(rename = "workspaceID", skip_serializing_if = "Option::is_none")]
    pub(super) workspace_id: Option<&'a str>,
}

pub(in crate::wire) fn encode_sse<T: serde::Serialize>(
    event: &T,
    sse_limits: SseLimits,
) -> Result<Bytes, SseError> {
    let mut values: WireLimitValues = WIRE_PRODUCTION_LIMITS;
    values.page_bytes = sse_limits.event_bytes();
    let limits = WireLimits::try_new(values).map_err(|_| SseError::EventBytes)?;
    let json = encode_page(event, limits).map_err(|_| SseError::EventBytes)?;
    let capacity = json.len().checked_add(23).ok_or(SseError::FrameBytes)?;
    if capacity > sse_limits.frame_bytes() {
        return Err(SseError::FrameBytes);
    }
    let mut frame = Vec::with_capacity(capacity);
    frame.extend_from_slice(b"event: message\n");
    frame.extend_from_slice(b"data: ");
    frame.extend_from_slice(&json);
    frame.extend_from_slice(b"\n\n");
    Ok(Bytes::from(frame))
}

pub(in crate::wire) fn sse_response<T>(body: T) -> axum::response::Response
where
    T: hyper::body::Body<Data = Bytes, Error = io::Error> + Send + 'static,
{
    let mut response = Response::new(Body::new(body));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.into_response()
}
