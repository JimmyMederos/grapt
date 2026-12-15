//! The in-process connection: the requests and the event stream of
//! [`crate::http::HttpConnection`], served by a [`LocalHost`] in this process.
//!
//! Requests are built by the same code the socket connection uses, so the
//! service is sent the same target, the same headers and the same body
//! bytes, and answers through its whole ingress: credential, seal, body
//! bound and routes. Only the socket, the HTTP framing and the port are
//! gone. The event stream is the `/api/event` route's own body, with its
//! positions, resume and gaps, polled without blocking or waited on by a
//! dedicated reader that its cancellation guard interrupts. Background reads,
//! catalog, operator and tool requests run on the host while the caller
//! polls, under the allowances a socket's lanes spend, and so does a
//! reconnect. Ending a stream never waits; the host opens the next one only
//! once the route has let go of the last.
//!
//! A pinned product is checked through the host's health route, as the
//! socket connection checks it, so both answer for the same identity.
use std::fmt;
use std::num::NonZeroUsize;
use std::time::Duration;

use grapt_api::{
    LocalError, LocalHost, LocalOpen, LocalOpening, LocalPending, LocalRequest, LocalStream,
    LocalStreamCancel, ProductHealth, StreamRead, PRODUCT_HEALTH_PATH,
};

use crate::allowance::{self, Limit};
use crate::bounds::Bounds;
use crate::connection::{Connection, ResumeToken, StreamBinding};
use crate::contract::Method;
use crate::http::{BasicCredential, STARTUP_ACTIVE_ALLOWANCE};
use crate::outgoing::{self, READ_TIMEOUT};
use crate::subscription;
use crate::transport::{
    FramePoll, SseReader, Transport, TransportError, WireRequest, WireResponse,
};
use crate::watched::WatchedSessions;

#[cfg(feature = "async-http")]
mod asynchronous;
#[cfg(feature = "async-http")]
pub use asynchronous::{AsyncLocal, LocalEvents, LocalSubscription};

mod lane;
use lane::Lane;

/// Assemble a local request from the same wire parts sent to a socket.
fn local_request(
    method: Method,
    target: String,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
) -> LocalRequest {
    let mut request = LocalRequest::new(method.as_str(), target);
    for (name, value) in headers {
        request = request.header(name, value.clone());
    }
    match body {
        Some(body) => request.body(body.to_vec()),
        None => request,
    }
}

/// The endpoint a local stream's binding names: every local host is this
/// process.
const ENDPOINT: &str = "in-process";

/// Unread stream chunks a subscription holds before the route waits.
const STREAM_CHUNKS: usize = 64;

/// A reconnect in progress: a pinned product is checked, the host lets go of
/// the old stream, then the new one's status arrives, all within one
/// allowance.
struct Reconnect {
    deadline: tokio::time::Instant,
    /// The pinned product's check, until it has passed.
    identity: Identity,
    opening: Option<LocalOpening>,
}

/// Where a reconnect's check of the pinned product stands.
enum Identity {
    Unchecked,
    Checking(LocalPending),
    Passed,
}

/// A connection to a service in this process.
pub struct LocalConnection {
    host: LocalHost,
    credential: BasicCredential,
    bounds: Bounds,
    /// The live `/api/event` subscription, if one is open. `None` is an
    /// ordinary state: live delivery is advisory and the client reconciles.
    stream: Option<LocalStream>,
    /// A reconnect being polled, if one is.
    reconnect: Option<Reconnect>,
    reader: SseReader,
    watched: WatchedSessions,
    /// A subscribe refusal the next `poll_frame` reports, so it is never
    /// mistaken for "not subscribed".
    refusal: Option<TransportError>,
    resume: Option<ResumeToken>,
    stream_binding: Option<StreamBinding>,
    /// The active allowance an observed startup form may spend.
    startup_active_allowance: Duration,
    pending_read: Option<Lane>,
    pending_catalog: Option<Lane>,
    pending_operator: Option<Lane>,
    pending_tools: Option<Lane>,
    /// The product this connection attached to, checked on request.
    expected_product: Option<ProductHealth>,
}

impl fmt::Debug for LocalConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // By hand, so adding a field cannot start printing one.
        formatter
            .debug_struct("LocalConnection")
            .field("credential", &self.credential)
            .field("subscribed", &self.stream.is_some())
            .finish()
    }
}

impl LocalConnection {
    /// Attach to `host` with the credential every request carries.
    pub fn new(host: LocalHost, credential: BasicCredential, bounds: Bounds) -> Self {
        Self {
            host,
            credential,
            bounds,
            stream: None,
            reconnect: None,
            reader: SseReader::new(bounds),
            watched: WatchedSessions::default(),
            refusal: None,
            resume: None,
            stream_binding: None,
            startup_active_allowance: STARTUP_ACTIVE_ALLOWANCE,
            pending_read: None,
            pending_catalog: None,
            pending_operator: None,
            pending_tools: None,
            expected_product: None,
        }
    }

    /// An independent connection to the same host, with the same credential,
    /// bounds and pinned product, and no stream or pending request.
    pub fn peer(&self) -> Self {
        let mut peer = Self::new(self.host.clone(), self.credential.clone(), self.bounds);
        peer.expected_product = self.expected_product.clone();
        peer
    }

    /// The product the host's health route names.
    pub fn product_health(&self) -> Result<ProductHealth, TransportError> {
        crate::product::observed(self.health()?)
    }

    /// Refuse, from now on, any product but `health`.
    pub fn pin_product(&mut self, health: ProductHealth) {
        self.expected_product = Some(health);
    }

    /// Check the host still names the pinned product. Blocking; a connection
    /// with no pin has nothing to check.
    pub fn verify_pinned_product(&self) -> Result<(), TransportError> {
        match &self.expected_product {
            Some(expected) => crate::product::verify(expected, self.health()?),
            None => Ok(()),
        }
    }

    fn health(&self) -> Result<WireResponse, TransportError> {
        let reply = self
            .host
            .exchange(
                self.health_request(),
                crate::product::HEALTH_BYTES,
                READ_TIMEOUT,
            )
            .map_err(failure)?;
        Ok(WireResponse {
            status: reply.status,
            body: reply.body,
        })
    }

    fn health_request(&self) -> LocalRequest {
        self.request(Method::Get, PRODUCT_HEALTH_PATH, &[], None)
    }

    /// Before a recovery subscribes: the pinned product, if any, is the one
    /// the host names now.
    fn recheck_pinned(&self) -> Result<(), TransportError> {
        match &self.expected_product {
            Some(expected) => crate::product::recheck(expected, self.health()?),
            None => Ok(()),
        }
    }

    /// Advance a reconnect's check of the pinned product without waiting:
    /// whether it has passed.
    fn poll_identity(&self, identity: &mut Identity) -> Result<bool, TransportError> {
        let Some(expected) = &self.expected_product else {
            return Ok(true);
        };
        if let Identity::Unchecked = identity {
            let pending = self
                .host
                .start_exchange(self.health_request(), crate::product::HEALTH_BYTES)
                .map_err(failure)?;
            *identity = Identity::Checking(pending);
        }
        let Identity::Checking(pending) = identity else {
            return Ok(true);
        };
        let Some(reply) = pending.try_take() else {
            return Ok(false);
        };
        let reply = reply.map_err(failure)?;
        crate::product::recheck(
            expected,
            WireResponse {
                status: reply.status,
                body: reply.body,
            },
        )?;
        *identity = Identity::Passed;
        Ok(true)
    }

    /// Watch exactly these Sessions; an open stream registered others, so it
    /// ends and the next subscribe registers these.
    pub fn adopt_watched(&mut self, watched: WatchedSessions) {
        if self.watched != watched {
            self.watched = watched;
            self.close_stream();
        }
    }

    /// Wait on a dedicated reader thread until a frame, a gap or the end of
    /// the stream. Dropping the guard from [`Self::stream_cancellation`] ends
    /// the wait from any thread.
    pub fn wait_frame(&mut self) -> Result<FramePoll, TransportError> {
        loop {
            if let Some(frame) = self.buffered_frame() {
                return Ok(frame);
            }
            let Some(stream) = self.stream.as_mut() else {
                return Ok(FramePoll::Closed);
            };
            let read = stream.wait_next().map_err(failure)?;
            match self.take(read)? {
                FramePoll::Idle => {}
                frame => return Ok(frame),
            }
        }
    }

    /// A guard that ends the open stream when dropped, from any thread, or
    /// `None` when no stream is open.
    pub fn stream_cancellation(&self) -> Option<LocalStreamCancel> {
        self.stream.as_ref().map(LocalStream::cancellation)
    }

    /// End the open stream, or the reconnect opening one, without waiting.
    /// The host keeps it until its route lets go.
    fn close_stream(&mut self) {
        self.stream = None;
        self.reconnect = None;
    }

    /// Start `request` in the background under `limit`.
    fn start(&self, request: &WireRequest, limit: Limit) -> Result<Lane, TransportError> {
        let local = self.request(
            request.operation().method(),
            request.path(),
            request.query(),
            request.body(),
        );
        let pending = self
            .host
            .start_exchange(local, self.bounds.max_response_bytes)
            .map_err(failure)?;
        Ok(Lane::new(pending, limit, self.startup_active_allowance))
    }

    fn binding(&self) -> StreamBinding {
        subscription::binding(
            ENDPOINT.to_owned(),
            self.credential.header_value(),
            self.watched.current(),
        )
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<&[u8]>,
    ) -> LocalRequest {
        let binding = self.binding();
        let resume = subscription::resume_id(self.resume.as_ref(), &binding);
        let headers = outgoing::headers(
            method,
            path,
            self.credential.header_value(),
            resume,
            body.is_some(),
        );
        local_request(method, outgoing::target(path, query), &headers, body)
    }

    /// The subscribe request for the Sessions watched now.
    fn subscribe_request(&self) -> Result<LocalRequest, TransportError> {
        let subscribe = subscription::request(&self.watched)?;
        Ok(self.request(Method::Get, subscribe.path(), subscribe.query(), None))
    }

    /// One subscribe attempt: a stream, or why there is none.
    fn open_stream(&mut self) -> Result<(), TransportError> {
        let request = self.subscribe_request()?;
        let open = self
            .host
            .open_stream(request, READ_TIMEOUT, capacity())
            .map_err(opening_failure)?;
        self.install(open)
    }

    /// Read from `open`'s stream from now on. A stream that opens answers any
    /// refusal left unread.
    fn install(&mut self, open: LocalOpen) -> Result<(), TransportError> {
        match open {
            LocalOpen::Refused(status) => Err(subscription::refusal(status)),
            LocalOpen::Stream(stream) => {
                self.reader = subscription::reader(self.bounds);
                self.stream_binding = Some(self.binding());
                self.stream = Some(stream);
                self.refusal = None;
                Ok(())
            }
        }
    }

    /// What one read of the stream gives the caller.
    fn take(&mut self, read: StreamRead) -> Result<FramePoll, TransportError> {
        match read {
            StreamRead::Chunk(chunk) => {
                match self.reader.push_bytes(&chunk) {
                    // An oversized frame marks the reader; the next poll
                    // reports the gap.
                    Ok(_) | Err(TransportError::FrameTooLarge { .. }) => {}
                    Err(error) => return Err(error),
                }
                Ok(self.buffered_frame().unwrap_or(FramePoll::Idle))
            }
            StreamRead::Idle => Ok(FramePoll::Idle),
            // An end, graceful or not, is ordinary: the client reconciles.
            StreamRead::Ended | StreamRead::Failed(_) => {
                self.close_stream();
                Ok(FramePoll::Closed)
            }
        }
    }

    fn buffered_frame(&mut self) -> Option<FramePoll> {
        if self.reader.overflowed() {
            // No suffix of a refused frame may be read as another event.
            self.close_stream();
            self.reader = SseReader::new(self.bounds);
            return Some(FramePoll::Gap);
        }
        self.reader.take_frame()
    }
}

fn capacity() -> NonZeroUsize {
    NonZeroUsize::new(STREAM_CHUNKS).unwrap_or(NonZeroUsize::MIN)
}

/// The reason a subscribe waits for the host to let go of the last stream.
fn releasing() -> TransportError {
    TransportError::Unavailable {
        reason: LocalError::Releasing.to_string(),
    }
}

/// A subscribe's failure. A stream dropped before its status ended before any
/// event was read, so it is an outage to retry, as a socket closed before its
/// response is.
fn opening_failure(error: LocalError) -> TransportError {
    match error {
        LocalError::Dropped => TransportError::Unavailable {
            reason: error.to_string(),
        },
        other => failure(other),
    }
}

/// The transport failure a local one is. Past the hand-over the service may
/// have acted, so a missing answer is never read as "nothing happened".
fn failure(error: LocalError) -> TransportError {
    match error {
        LocalError::TimedOut
        | LocalError::Dropped
        | LocalError::Failed(_)
        | LocalError::StreamFailed(_) => TransportError::AfterSendLocal(error),
        LocalError::TooLarge { bound, .. } => TransportError::ResponseTooLarge { bound },
        LocalError::RefusalUnread { status, source } => TransportError::LocalStatus {
            status,
            source: *source,
        },
        LocalError::Releasing => releasing(),
        LocalError::InsideRuntime | LocalError::Invalid(_) | LocalError::Start(_) => {
            TransportError::Io {
                reason: error.to_string(),
            }
        }
    }
}

impl Transport for LocalConnection {
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        let operation = request.operation();
        let local = self.request(
            operation.method(),
            request.path(),
            request.query(),
            request.body(),
        );
        let reply = self
            .host
            .exchange(
                local,
                self.bounds.max_response_bytes,
                outgoing::allowance(operation),
            )
            .map_err(failure)?;
        Ok(WireResponse {
            status: reply.status,
            body: reply.body,
        })
    }
}

impl Connection for LocalConnection {
    fn poll_frame(&mut self) -> Result<FramePoll, TransportError> {
        if let Some(refusal) = self.refusal.take() {
            return Err(refusal);
        }
        if let Some(frame) = self.buffered_frame() {
            return Ok(frame);
        }
        let Some(stream) = self.stream.as_mut() else {
            return Ok(FramePoll::Closed);
        };
        let read = stream.try_next();
        self.take(read)
    }

    fn resubscribe(&mut self) {
        self.close_stream();
        self.reader = SseReader::new(self.bounds);
        self.refusal = None;
        // A host that names another product than the pinned one, or cannot
        // say, is never subscribed to, and the next poll says why.
        if let Err(refusal) = self.recheck_pinned() {
            self.refusal = Some(refusal);
            return;
        }
        // A refusing status, or a host still letting go of the last stream,
        // is reported by the next poll, never mistaken for "not subscribed".
        match self.open_stream() {
            Ok(()) => {}
            Err(
                refusal @ (TransportError::Status { .. }
                | TransportError::LocalStatus { .. }
                | TransportError::ServerTooOld { .. }
                | TransportError::Unavailable { .. }),
            ) => self.refusal = Some(refusal),
            // Anything else leaves the client reconciling from durable truth,
            // where a client with no live stream belongs.
            Err(_) => {}
        }
    }

    fn subscribed(&self) -> bool {
        self.stream.is_some()
    }

    fn retire_stream(&mut self) {
        self.close_stream();
        self.reader = SseReader::new(self.bounds);
    }

    fn watch_session(&mut self, session: Option<grapt_types::SessionId>) -> bool {
        let changed = self.watched.show(session);
        if changed {
            // The open stream registered the Session being left; the next
            // subscribe registers the one shown now.
            self.close_stream();
        }
        changed
    }

    fn stream_binding(&self) -> Option<StreamBinding> {
        self.stream.as_ref().and(self.stream_binding.clone())
    }

    fn resume_from(&mut self, token: Option<ResumeToken>) {
        self.resume = subscription::accepted(token);
    }

    fn begin_reconnect(&mut self) -> Result<Option<bool>, TransportError> {
        self.close_stream();
        self.pending_read = None;
        self.reader = SseReader::new(self.bounds);
        self.refusal = None;
        self.reconnect = Some(Reconnect {
            deadline: tokio::time::Instant::now() + READ_TIMEOUT,
            identity: Identity::Unchecked,
            opening: None,
        });
        self.poll_reconnect()
    }

    fn poll_reconnect(&mut self) -> Result<Option<bool>, TransportError> {
        let Some(mut attempt) = self.reconnect.take() else {
            return Ok(Some(self.subscribed()));
        };
        // An attempt past its allowance neither subscribes nor accepts a late
        // answer.
        if tokio::time::Instant::now() >= attempt.deadline {
            return Err(match (&attempt.identity, &attempt.opening) {
                (Identity::Checking(_), _) | (_, Some(_)) => allowance::elapsed(),
                _ => releasing(),
            });
        }
        if !self.poll_identity(&mut attempt.identity)? {
            self.reconnect = Some(attempt);
            return Ok(None);
        }
        if attempt.opening.is_none() {
            // Built now, so it names the Session watched at this moment.
            let request = self.subscribe_request()?;
            match self.host.start_stream(request, capacity()) {
                Ok(opening) => attempt.opening = Some(opening),
                // The host still holds an ended stream: wait for it.
                Err(LocalError::Releasing) => {}
                Err(error) => return Err(opening_failure(error)),
            }
        }
        match attempt.opening.as_mut().and_then(LocalOpening::try_open) {
            // The opener ran while a stream was still being let go of: wait
            // for it, then open again.
            Some(Err(LocalError::Releasing)) => {
                attempt.opening = None;
                self.reconnect = Some(attempt);
                Ok(None)
            }
            Some(open) => {
                self.install(open.map_err(opening_failure)?)?;
                Ok(Some(true))
            }
            None => {
                self.reconnect = Some(attempt);
                Ok(None)
            }
        }
    }

    fn begin_read(
        &mut self,
        request: &WireRequest,
    ) -> Result<Option<WireResponse>, TransportError> {
        self.pending_read = Some(self.start(request, allowance::read(request.operation()))?);
        Ok(None)
    }
    fn poll_read(&mut self) -> Result<Option<WireResponse>, TransportError> {
        lane::poll(&mut self.pending_read)
    }
    fn cancel_read(&mut self) {
        self.pending_read = None;
    }

    fn begin_catalog(
        &mut self,
        request: &WireRequest,
    ) -> Result<Option<WireResponse>, TransportError> {
        self.pending_catalog = Some(self.start(request, allowance::catalog(request.operation()))?);
        Ok(None)
    }
    fn poll_catalog(&mut self) -> Result<Option<WireResponse>, TransportError> {
        lane::poll(&mut self.pending_catalog)
    }
    fn catalog_human_wait(&mut self, waiting: bool) {
        if let Some(lane) = &mut self.pending_catalog {
            lane.human_wait(waiting);
        }
    }
    fn cancel_catalog(&mut self) {
        self.pending_catalog = None;
    }

    fn begin_operator(
        &mut self,
        request: &WireRequest,
    ) -> Result<Option<WireResponse>, TransportError> {
        self.pending_operator =
            Some(self.start(request, allowance::operator(request.operation()))?);
        Ok(None)
    }
    fn poll_operator(&mut self) -> Result<Option<WireResponse>, TransportError> {
        lane::poll(&mut self.pending_operator)
    }
    fn operator_human_wait(&mut self, waiting: bool) {
        if let Some(lane) = &mut self.pending_operator {
            lane.human_wait(waiting);
        }
    }
    fn cancel_operator(&mut self) {
        self.pending_operator = None;
    }

    fn begin_tool_read(
        &mut self,
        request: &WireRequest,
    ) -> Result<Option<WireResponse>, TransportError> {
        self.pending_tools = Some(self.start(request, allowance::read(request.operation()))?);
        Ok(None)
    }
    fn poll_tool_read(&mut self) -> Result<Option<WireResponse>, TransportError> {
        lane::poll(&mut self.pending_tools)
    }
    fn cancel_tool_read(&mut self) {
        self.pending_tools = None;
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    #[test]
    fn an_unreadable_local_refusal_keeps_its_status_and_cause() {
        let err = failure(LocalError::RefusalUnread {
            status: 502,
            source: Box::new(LocalError::TimedOut),
        });
        let status = TransportError::Status { status: 502 };
        assert_eq!(err.to_string(), status.to_string());
        assert_eq!(err.is_transient(), status.is_transient());
        assert_eq!(err.is_after_send(), status.is_after_send());
        assert_eq!(
            err.source()
                .and_then(|cause| cause.downcast_ref::<LocalError>()),
            Some(&LocalError::TimedOut)
        );
    }
}
