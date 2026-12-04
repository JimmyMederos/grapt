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
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::http::{Request, Response};
use hyper::body::Frame;

use super::AuthenticatedApiService;
use crate::admission::TransportPeer;

mod host;
pub use host::{
    LocalError, LocalHost, LocalOpen, LocalOpening, LocalPending, LocalReply, LocalRequest,
    LocalStream, LocalStreamCancel, ReplyBounds, StreamRead, MAX_STREAM_CHUNKS,
};

impl AuthenticatedApiService {
    /// Serve one request in-process. The request carries its credential in
    /// its `Authorization` header, as on the wire; the answer is whatever
    /// the host would have sent, including a refusal.
    ///
    /// The caller's extensions are discarded, as a socket would never carry
    /// them, and the request is marked as coming from this process: routes
    /// that serve only this machine treat it as they treat a loopback peer.
    pub fn call_local(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Response<LocalBody>> + Send + 'static {
        let mut request = request.map(Body::from);
        let extensions = request.extensions_mut();
        extensions.clear();
        extensions.insert(TransportPeer::in_process());
        let answer = self.dispatch(request);
        async move {
            match answer.await {
                Ok(response) => response.map(LocalBody),
                Err(never) => match never {},
            }
        }
    }
}

/// A local response body, read frame by frame through [`hyper::body::Body`].
/// A streaming route's body ends only when its stream does.
#[derive(Debug)]
pub struct LocalBody(Body);

impl hyper::body::Body for LocalBody {
    type Data = Bytes;
    type Error = LocalBodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, LocalBodyError>>> {
        Pin::new(&mut self.0)
            .poll_frame(context)
            .map_err(|error| LocalBodyError(error.to_string()))
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.0.size_hint()
    }
}

/// The route's body failed while it was being read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the local response body failed: {0}")]
pub struct LocalBodyError(String);
