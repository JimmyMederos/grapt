//! In-process ingress for a synchronous caller.
//!
//! [`AuthenticatedApiService::call_local`] is async, and a client whose core
//! never awaits cannot drive it. [`LocalHost`] runs each call on a Tokio
//! runtime, either one the caller already has or one it starts, and answers
//! with std types only: a status and bytes, or a stream of byte chunks. The
//! request still passes the service's whole path; only the waiting moves here.
//!
//! Every wait is bounded. A call that outlives its allowance is aborted on the
//! runtime and answered as timed out, a response larger than its bound is
//! refused while it is read, and a stream reaches its reader through a bounded
//! channel, so a reader that stops reading stops the route's stream too.
//! Streams are released through their host; see [`stream`].
//!
//! Blocking for an answer inside an async task could stall the very runtime
//! that must produce it, so a blocking call made from inside any Tokio runtime
//! is refused with [`LocalError::InsideRuntime`] rather than risked. A caller
//! inside a runtime awaits [`LocalHost::send`] and [`LocalHost::open`].
use core::num::NonZeroUsize;
use core::pin::Pin;
use std::future::poll_fn;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response};
use hyper::body::Body as _;
use tokio::runtime::Handle;
use tokio::task::AbortHandle;

use super::{AuthenticatedApiService, LocalBody};

mod stream;
use stream::Releases;
pub use stream::{
    LocalOpen, LocalOpening, LocalStream, LocalStreamCancel, StreamRead, MAX_STREAM_CHUNKS,
};

/// A synchronous handle on one service, served in this process.
///
/// Cloning shares the service and the runtime. When this host started its own
/// runtime, the runtime stops once the last clone is dropped.
#[derive(Clone)]
pub struct LocalHost {
    service: AuthenticatedApiService,
    runtime: Arc<Runtime>,
    releases: Arc<Releases>,
    cancelled: Option<tokio::sync::watch::Sender<bool>>,
}

impl core::fmt::Debug for LocalHost {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.debug_struct("LocalHost").finish_non_exhaustive()
    }
}

/// How long a host's own runtime may take to stop once it is dropped.
const SHUTDOWN_ALLOWANCE: Duration = Duration::from_secs(1);

/// How long dropping a host waits for its runtime's thread: one allowance to
/// leave its current task, one to shut down. A route stuck past that is left
/// running on its own thread rather than holding the dropper.
const DRIVER_EXIT_ALLOWANCE: Duration = Duration::from_secs(2);

/// One request, as a client addresses it on the wire.
#[derive(Clone)]
pub struct LocalRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl core::fmt::Debug for LocalRequest {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Any header value or query parameter may carry a credential or a
        // code, so only the path, the header names and the body's length are
        // shown.
        let headers: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        let target = match self.target.split_once('?') {
            Some((path, _)) => format!("{path}?<redacted>"),
            None => self.target.clone(),
        };
        formatter
            .debug_struct("LocalRequest")
            .field("method", &self.method)
            .field("target", &target)
            .field("headers", &headers)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

impl LocalRequest {
    /// `target` is the path with its encoded query, as on a request line.
    pub fn new(method: &str, target: impl Into<String>) -> Self {
        Self {
            method: method.to_owned(),
            target: target.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    pub fn body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }

    fn build(self) -> Result<Request<Bytes>, LocalError> {
        let invalid = |what: &str| LocalError::Invalid(what.to_owned());
        let method =
            Method::from_bytes(self.method.as_bytes()).map_err(|_| invalid("request method"))?;
        let mut request = Request::builder()
            .method(method)
            .uri(self.target)
            .body(Bytes::from(self.body))
            .map_err(|_| invalid("request target"))?;
        for (name, value) in self.headers {
            let name =
                HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid("header name"))?;
            let value = HeaderValue::from_str(&value).map_err(|_| invalid("header value"))?;
            request.headers_mut().append(name, value);
        }
        Ok(request)
    }
}

/// A complete, bounded response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalReply {
    pub status: u16,
    /// As [`retry_after`] reads the answer's headers.
    pub retry_after: Option<Duration>,
    pub body: Vec<u8>,
}

/// The longest wait the `Retry-After` fields in `headers` name.
pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get_all(RETRY_AFTER)
        .iter()
        .filter_map(|value| retry_after_field(value.to_str().ok()?))
        .max()
}

/// The delta-seconds one `Retry-After` value names: ASCII digits alone, in
/// optional spaces or tabs. More seconds than can be counted is still a wait,
/// never a missing one. A date, a sign or anything else names none.
pub fn retry_after_field(value: &str) -> Option<Duration> {
    let digits = value.trim_matches([' ', '\t']);
    let counted = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
    counted.then(|| digits.parse().map_or(Duration::MAX, Duration::from_secs))
}

/// How much of an answer an awaited call reads: a success up to `success`
/// bytes, any other status up to `refusal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyBounds {
    pub success: usize,
    pub refusal: usize,
}

impl ReplyBounds {
    /// One bound for every status.
    pub fn same(bound: usize) -> Self {
        Self {
            success: bound,
            refusal: bound,
        }
    }

    fn for_status(self, status: u16) -> usize {
        if (200..300).contains(&status) {
            self.success
        } else {
            self.refusal
        }
    }
}

/// A request served in the background; [`Self::try_take`] never waits.
/// Dropping it abandons the request.
#[derive(Debug)]
pub struct LocalPending {
    answered: Receiver<Result<LocalReply, LocalError>>,
    task: AbortHandle,
}

impl LocalPending {
    /// The answer, once it has arrived.
    pub fn try_take(&mut self) -> Option<Result<LocalReply, LocalError>> {
        match self.answered.try_recv() {
            Ok(answer) => Some(answer),
            Err(TryRecvError::Empty) => None,
            // The task was dropped unrun or mid-way.
            Err(TryRecvError::Disconnected) => Some(Err(LocalError::Dropped)),
        }
    }

    fn wait(self, allowance: Duration) -> Result<LocalReply, LocalError> {
        match self.answered.recv_timeout(allowance) {
            Ok(answer) => answer,
            // Dropping the pending request aborts it.
            Err(RecvTimeoutError::Timeout) => Err(LocalError::TimedOut),
            Err(RecvTimeoutError::Disconnected) => Err(LocalError::Dropped),
        }
    }
}

impl Drop for LocalPending {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Aborts an awaited call's task when the awaiting future is dropped.
struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Why a local call has no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LocalError {
    #[error(
        "a blocking local call was made inside a Tokio runtime; call it from a dedicated OS \
         thread outside any Tokio runtime"
    )]
    InsideRuntime,
    /// The call was dropped unanswered: its route panicked or the runtime
    /// stopped. It was handed over, so the service may have acted on it.
    #[error("the local call was dropped before it answered")]
    Dropped,
    /// The request was handed to the service, so it may have acted on it.
    #[error("the local call had no answer within its allowance")]
    TimedOut,
    /// The answer's status is kept: a refusal stays legible even when its
    /// body is too large to read.
    #[error("the local response with status {status} exceeded its {bound}-byte bound")]
    TooLarge { bound: usize, status: u16 },
    /// A refusal arrived, but its body failed or outlived the allowance. The
    /// status is still the answer.
    #[error("the local response with status {status} could not be read: {}", refusal_detail(.source))]
    RefusalUnread {
        status: u16,
        #[source]
        source: Box<LocalError>,
    },
    #[error("the local request could not be built: {0}")]
    Invalid(String),
    #[error("the local response body failed: {0}")]
    Failed(#[source] super::LocalBodyError),
    #[error("the local response body failed: {0}")]
    StreamFailed(#[source] Box<LocalError>),
    #[error("the local runtime could not start: {0}")]
    Start(String),
    /// A stream this host ended is still held by its route, so a new one
    /// would compete with it for what it holds.
    #[error("a stream this host ended has not been released yet")]
    Releasing,
}

fn refusal_detail(error: &LocalError) -> &dyn std::fmt::Display {
    if let LocalError::Failed(body) = error {
        body
    } else {
        error
    }
}

impl LocalHost {
    /// Serve `service` on a runtime the caller already runs.
    pub fn on(service: AuthenticatedApiService, runtime: Handle) -> Self {
        Self {
            service,
            runtime: Arc::new(Runtime::Shared(runtime)),
            cancelled: None,
            releases: Arc::default(),
        }
    }

    /// Like [`Self::on`], with a cancellation signal shared by this client
    /// and its clones. Other clients keep their own lifetimes.
    pub fn scoped(service: AuthenticatedApiService, runtime: Handle) -> Self {
        Self {
            cancelled: Some(tokio::sync::watch::Sender::new(false)),
            ..Self::on(service, runtime)
        }
    }

    /// Cancel this scope's exchanges and streams and refuse future requests.
    /// Unscoped hosts leave cancellation to the individual request owners.
    pub fn cancel_routes(&self) {
        if let Some(cancelled) = &self.cancelled {
            cancelled.send_replace(true);
        }
    }

    fn spawn_route(
        &self,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<AbortHandle, LocalError> {
        let runtime = self.runtime.handle();
        let Some(cancelled) = &self.cancelled else {
            return Ok(runtime.spawn(work).abort_handle());
        };
        // Subscribe before checking the fence. A concurrent shutdown is
        // either already visible or wakes this task, even before its first poll.
        let mut stop = cancelled.subscribe();
        if *stop.borrow() {
            return Err(LocalError::Dropped);
        }
        let task = runtime.spawn(async move {
            tokio::select! {
                biased;
                _ = stop.changed() => (),
                () = work => (),
            }
        });
        Ok(task.abort_handle())
    }

    /// Serve `service` on a current-thread runtime of its own, driven by one
    /// thread that stops when the last clone of this host is dropped. A
    /// service whose routes need a multi-thread runtime, such as one that
    /// calls `block_in_place`, is served with [`Self::on`] instead.
    pub fn start(service: AuthenticatedApiService) -> Result<Self, LocalError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| LocalError::Start(error.to_string()))?;
        let handle = runtime.handle().clone();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (exiting, exited) = sync_channel::<()>(0);
        let thread = std::thread::Builder::new()
            .name("grapt-local-host".to_owned())
            .spawn(move || {
                // Dropped last, once the runtime is shut down.
                let _exiting = exiting;
                runtime.block_on(async {
                    let _ = stopped.await;
                });
                // A blocking task that never returns must not hold the
                // host's teardown forever.
                runtime.shutdown_timeout(SHUTDOWN_ALLOWANCE);
            })
            .map_err(|error| LocalError::Start(error.to_string()))?;
        Ok(Self {
            service,
            cancelled: None,
            runtime: Arc::new(Runtime::Owned {
                handle,
                stop: Some(stop),
                // Never joined: the handle detaches when dropped here.
                driver: thread.thread().id(),
                exited: Mutex::new(exited),
            }),
            releases: Arc::default(),
        })
    }

    /// Why the service's host ended, once it has: it stopped, or it no longer
    /// runs the work it was given. `None` while it does; it never waits.
    pub fn ended(&self) -> Option<String> {
        self.service.local_end()
    }

    /// Serve one request and read its whole response, refusing a body larger
    /// than `bound` while it is read.
    pub fn exchange(
        &self,
        request: LocalRequest,
        bound: usize,
        allowance: Duration,
    ) -> Result<LocalReply, LocalError> {
        refuse_inside_runtime()?;
        self.start_exchange(request, bound)?.wait(allowance)
    }

    /// As [`Self::exchange`], in the background: the caller polls for the
    /// answer and owns its own allowance. It never blocks.
    pub fn start_exchange(
        &self,
        request: LocalRequest,
        bound: usize,
    ) -> Result<LocalPending, LocalError> {
        let (answer, answered) = sync_channel(1);
        // The only send on a one-slot channel never waits.
        let task = self.spawn_exchange(request, ReplyBounds::same(bound), None, move |reply| {
            let _ = answer.send(reply);
        })?;
        Ok(LocalPending { answered, task })
    }

    /// As [`Self::exchange`], awaited, for a caller inside a Tokio runtime.
    /// The request is handed to the service when the future is first polled,
    /// and dropping the future aborts the route's task. A refusal whose body
    /// fails, outgrows its bound or outlives `allowance` keeps its status.
    pub async fn send(
        &self,
        request: LocalRequest,
        bounds: ReplyBounds,
        allowance: Duration,
    ) -> Result<LocalReply, LocalError> {
        // An allowance too long to add is unbounded.
        let deadline = tokio::time::Instant::now().checked_add(allowance);
        let (head, headed) = tokio::sync::oneshot::channel();
        let (answer, answered) = tokio::sync::oneshot::channel();
        let task = self.spawn_exchange(request, bounds, Some(head), move |reply| {
            let _ = answer.send(reply);
        })?;
        let _abort = AbortOnDrop(task);
        let status = match within(deadline, headed).await {
            Some(Ok(status)) => status,
            Some(Err(_)) => return Err(LocalError::Dropped),
            None => return Err(LocalError::TimedOut),
        };
        match within(deadline, answered).await {
            Some(Ok(answer)) => answer,
            Some(Err(_)) => Err(refusal_read_error(status, LocalError::Dropped)),
            None => Err(refusal_read_error(status, LocalError::TimedOut)),
        }
    }

    /// Serve `request` on the runtime: its status goes to `head` once known,
    /// and its answer, read under the bound for that status, to `answer`.
    fn spawn_exchange(
        &self,
        request: LocalRequest,
        bounds: ReplyBounds,
        head: Option<tokio::sync::oneshot::Sender<u16>>,
        answer: impl FnOnce(Result<LocalReply, LocalError>) + Send + 'static,
    ) -> Result<AbortHandle, LocalError> {
        let request = request.build()?;
        let service = self.service.clone();
        self.spawn_route(async move {
            let response = service.call_local(request).await;
            let status = response.status().as_u16();
            let retry_after = retry_after(response.headers());
            if let Some(head) = head {
                let _ = head.send(status);
            }
            let reply = read_bounded(response, bounds.for_status(status))
                .await
                .map(|body| LocalReply {
                    status,
                    retry_after,
                    body,
                })
                .map_err(|error| refusal_read_error(status, error));
            answer(reply);
        })
    }

    /// Open a streaming request. Streams this host ended are released and
    /// its status arrives, both within `allowance`; a success streams its
    /// body through at most `capacity` unread chunks.
    pub fn open_stream(
        &self,
        request: LocalRequest,
        allowance: Duration,
        capacity: NonZeroUsize,
    ) -> Result<LocalOpen, LocalError> {
        refuse_inside_runtime()?;
        stream::bounded(capacity)?;
        // An allowance too long to add is unbounded.
        let deadline = tokio::time::Instant::now().checked_add(allowance);
        loop {
            if !self.releases.wait_until(deadline) {
                return Err(LocalError::Releasing);
            }
            let left = deadline.map_or(Duration::MAX, |deadline| {
                deadline.saturating_duration_since(tokio::time::Instant::now())
            });
            // An opener that found a stream ended meanwhile waits again.
            let answer = self
                .start_stream(request.clone(), capacity)
                .and_then(|opening| opening.wait(left));
            match answer {
                Err(LocalError::Releasing) => {}
                answer => return answer,
            }
        }
    }

    /// As [`Self::open_stream`], awaited, for a caller inside a Tokio
    /// runtime; the caller bounds it by dropping the future. Dropped while it
    /// waits for releases, it never asks the route; dropped later, the route
    /// it started is released through this host like any ended stream, so no
    /// later opener competes with it.
    pub async fn open(
        &self,
        request: LocalRequest,
        capacity: NonZeroUsize,
    ) -> Result<LocalOpen, LocalError> {
        stream::bounded(capacity)?;
        loop {
            self.releases.released_soon().await;
            // An opener that found a stream ended meanwhile waits again.
            let answer = match self.start_stream(request.clone(), capacity) {
                Ok(opening) => opening.opened().await,
                Err(error) => Err(error),
            };
            match answer {
                Err(LocalError::Releasing) => {}
                answer => return answer,
            }
        }
    }

    /// As [`Self::open_stream`], in the background: refused at once while a
    /// stream this host ended is held, and otherwise polled for its status.
    /// It never blocks.
    pub fn start_stream(
        &self,
        request: LocalRequest,
        capacity: NonZeroUsize,
    ) -> Result<LocalOpening, LocalError> {
        stream::open(self, request, capacity)
    }
}

/// `future`'s output, unless `deadline` passes first; `None` never passes.
async fn within<F: core::future::Future>(
    deadline: Option<tokio::time::Instant>,
    future: F,
) -> Option<F::Output> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, future).await.ok(),
        None => Some(future.await),
    }
}

fn refuse_inside_runtime() -> Result<(), LocalError> {
    match Handle::try_current() {
        Ok(_) => Err(LocalError::InsideRuntime),
        Err(_) => Ok(()),
    }
}

async fn next_chunk(body: &mut LocalBody) -> Option<Result<Bytes, LocalError>> {
    loop {
        let frame = poll_fn(|context| Pin::new(&mut *body).poll_frame(context)).await?;
        match frame {
            Ok(frame) => match frame.into_data() {
                Ok(data) => return Some(Ok(data)),
                // Trailers carry no body bytes.
                Err(_) => continue,
            },
            Err(error) => return Some(Err(LocalError::Failed(error))),
        }
    }
}

fn refusal_read_error(status: u16, error: LocalError) -> LocalError {
    if (200..300).contains(&status) || matches!(error, LocalError::TooLarge { .. }) {
        return error;
    }
    LocalError::RefusalUnread {
        status,
        source: Box::new(error),
    }
}

async fn read_bounded(response: Response<LocalBody>, bound: usize) -> Result<Vec<u8>, LocalError> {
    let status = response.status().as_u16();
    let mut body = response.into_body();
    // A declared size past the bound is refused before anything is read.
    if body.size_hint().lower() > bound as u64 {
        return Err(LocalError::TooLarge { bound, status });
    }
    let mut read = Vec::new();
    while let Some(chunk) = next_chunk(&mut body).await {
        let chunk = chunk?;
        if chunk.len() > bound.saturating_sub(read.len()) {
            return Err(LocalError::TooLarge { bound, status });
        }
        read.extend_from_slice(&chunk);
    }
    Ok(read)
}

enum Runtime {
    Shared(Handle),
    Owned {
        handle: Handle,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        driver: ThreadId,
        /// Disconnects once the runtime's thread has shut it down. Locked
        /// only so the host can be shared; it is read once, when dropped.
        exited: Mutex<Receiver<()>>,
    },
}

impl Runtime {
    fn handle(&self) -> &Handle {
        match self {
            Self::Shared(handle) | Self::Owned { handle, .. } => handle,
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Self::Owned {
            stop,
            driver,
            exited,
            ..
        } = self
        {
            if let Some(stop) = stop.take() {
                let _ = stop.send(());
            }
            // Wait, bounded, for the thread to shut its runtime down, and never
            // join it: a route blocking that thread, or a thread-local
            // destructor run after the signal, must not hold the dropper. The
            // runtime's own thread cannot wait for itself at all. A thread
            // still running when the wait ends finishes alone.
            if *driver != std::thread::current().id() {
                let exited = exited
                    .get_mut()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let _ = exited.recv_timeout(DRIVER_EXIT_ALLOWANCE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_longest_countable_retry_after_is_kept() {
        let wait = |values: &[&'static str]| {
            let values = values.iter().map(|value| HeaderValue::from_static(value));
            retry_after(&values.map(|value| (RETRY_AFTER, value)).collect())
        };
        assert_eq!(wait(&["7", "", "3", "soon"]), Some(Duration::from_secs(7)));
        assert_eq!(wait(&["1", "99999999999999999999"]), Some(Duration::MAX));
        assert_eq!(wait(&[" \t5 "]), Some(Duration::from_secs(5)));
        for none in ["+5", "-1", "1.5", "", "Wed, 21 Oct 2015 07:28:00 GMT"] {
            assert_eq!(wait(&[none]), None, "{none:?}");
        }
    }
}
