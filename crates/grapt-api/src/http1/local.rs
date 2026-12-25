//! In-process ingress: a request served with no socket.
//!
//! An embedded client speaks the same bytes a remote one does, so the only
//! saving allowed here is the transport itself: no TCP, no HTTP framing, no
//! port. Everything else is the host's own path. A local request passes the
//! desktop preflight, the one credential ingress, the principal seal, the
//! request body bound and the sealed routes exactly as a request read from a
//! connection does, and a streaming route such as `/api/event` answers with
//! the same frames, positions and resume behaviour.
//!
//! The host's connection admission (connections, in-flight requests and
//! streams, per-connection budgets and write allowances) bounds sockets, and
//! a local request has none. A local caller bounds its own concurrency and
//! reads each response body within its own limit.
//!
//! A synchronous caller drives this through [`LocalHost`].
//!
//! Local ingress closes with its host: an in-process caller can keep a clone
//! of the service after the host has released what the service writes to, so
//! [`AuthenticatedApiService::close_local`] refuses every later local request
//! and ends every open local response body.
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use axum::body::{Body, Bytes};
use axum::http::{Request, Response};
use hyper::body::Frame;

use super::AuthenticatedApiService;
use crate::admission::TransportPeer;

mod host;
pub use host::{
    retry_after, retry_after_field, LocalError, LocalHost, LocalOpen, LocalOpening, LocalPending,
    LocalReply, LocalRequest, LocalStream, LocalStreamCancel, ReplyBounds, StreamRead,
    MAX_STREAM_CHUNKS,
};

impl AuthenticatedApiService {
    /// Serve one request in-process. The request carries its credential in
    /// its `Authorization` header, as on the wire; the answer is whatever
    /// the host would have sent, including a refusal.
    ///
    /// The caller's extensions are discarded, as a socket would never carry
    /// them, and the request is marked as coming from this process: routes
    /// that serve only this machine treat it as they treat a loopback peer.
    ///
    /// Once local ingress is closed the answer is `503 Service Unavailable`
    /// and the route is never invoked.
    pub fn call_local(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Response<LocalBody>> + Send + 'static {
        let mut request = request.map(Body::from);
        let extensions = request.extensions_mut();
        extensions.clear();
        extensions.insert(TransportPeer::in_process());
        let service = self.clone();
        async move {
            let gate = Arc::clone(&service.inner.local);
            let _in_flight = gate.in_flight.read().await;
            if gate.closed.load(Ordering::Acquire) {
                return crate::wire::host_stopped_response()
                    .map(|body| LocalBody { body, gate: None });
            }
            match service.dispatch(request).await {
                Ok(response) => response.map(|body| LocalBody {
                    body,
                    gate: Some(Arc::clone(&gate)),
                }),
                Err(never) => match never {},
            }
        }
    }

    /// Close local ingress: refuse every later in-process request, end every
    /// open local response body at its next read, and return once the local
    /// requests already in flight have finished. Socket requests belong to
    /// the listener's host and are unaffected.
    pub async fn close_local(&self) {
        let gate = &self.inner.local;
        gate.closed.store(true, Ordering::Release);
        let _drained = gate.in_flight.write().await;
    }

    /// Refuse every later in-process request without waiting for those in
    /// flight: for a host that ends without its orderly stop.
    pub fn refuse_local(&self) {
        self.inner.local.closed.store(true, Ordering::Release);
    }

    /// Record why the host no longer does the work it was given, while it
    /// still answers reads. The first reason stands.
    pub fn note_local_end(&self, reason: &str) {
        let _first_stands = self.inner.local.ended.set(reason.to_owned());
    }

    fn local_end(&self) -> Option<String> {
        let gate = &self.inner.local;
        gate.ended.get().cloned().or_else(|| {
            gate.closed
                .load(Ordering::Acquire)
                .then(|| "the host stopped".to_owned())
        })
    }
}

/// Whether local ingress still admits requests. A request holds a read
/// guard from admission until its route answers; closing takes the write
/// guard, so it waits for exactly those requests.
#[derive(Debug, Default)]
pub(super) struct LocalGate {
    closed: AtomicBool,
    ended: OnceLock<String>,
    in_flight: tokio::sync::RwLock<()>,
}

/// A local response body, read frame by frame through [`hyper::body::Body`].
/// A streaming route's body ends when its stream does, or when local ingress
/// closes.
#[derive(Debug)]
pub struct LocalBody {
    body: Body,
    gate: Option<Arc<LocalGate>>,
}

impl LocalBody {
    fn closed(&self) -> bool {
        self.gate
            .as_ref()
            .is_some_and(|gate| gate.closed.load(Ordering::Acquire))
    }
}

impl hyper::body::Body for LocalBody {
    type Data = Bytes;
    type Error = LocalBodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, LocalBodyError>>> {
        if self.closed() {
            return Poll::Ready(None);
        }
        Pin::new(&mut self.body)
            .poll_frame(context)
            .map_err(|error| LocalBodyError(Arc::new(error)))
    }

    fn is_end_stream(&self) -> bool {
        self.closed() || self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

/// The route's body failed while it was being read.
#[derive(Debug, Clone, thiserror::Error)]
#[error("the local response body failed: {0}")]
pub struct LocalBodyError(#[source] Arc<axum::Error>);

impl PartialEq for LocalBodyError {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_string() == other.0.to_string()
    }
}

impl Eq for LocalBodyError {}
