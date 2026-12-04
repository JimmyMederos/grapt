//! Streaming responses: opened without waiting, read without blocking, and
//! released in their host's sight.
//!
//! A route's stream may hold something its service has few of, such as an
//! event subscriber slot, until its task is gone, which can be well after
//! its reader dropped it. So every stream a host opens is released through
//! that host: dropping a stream, or abandoning one still opening, registers
//! it, and the host opens no new stream until every registered one is gone.
//! No caller, however fresh, can race a slot an earlier stream still holds.
use core::num::NonZeroUsize;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use super::{next_chunk, LocalError, LocalRequest};
use crate::http1::{AuthenticatedApiService, LocalBody};

/// The most unread chunks a stream may hold before its route waits.
pub const MAX_STREAM_CHUNKS: usize = 4_096;

/// How often a wait for releases looks again.
const RELEASE_POLL: Duration = Duration::from_millis(1);

/// What a stream request was answered with.
#[derive(Debug)]
pub enum LocalOpen {
    /// A success status; the body arrives through the stream.
    Stream(LocalStream),
    /// Any other status. The route's body is dropped unread.
    Refused(u16),
}

/// One read of a [`LocalStream`]; it never waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamRead {
    Chunk(Vec<u8>),
    /// Nothing has arrived yet; the stream is still open.
    Idle,
    /// The route ended its stream.
    Ended,
    /// The route's body failed; the stream is over.
    Failed(String),
}

/// The streams one host's routes may still hold.
#[derive(Debug, Default)]
pub(super) struct Releases(Mutex<Vec<Receiver<()>>>);

impl Releases {
    fn held(&self) -> MutexGuard<'_, Vec<Receiver<()>>> {
        let mut held = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        held.retain(|finished| !matches!(finished.try_recv(), Err(TryRecvError::Disconnected)));
        held
    }

    fn hold(&self, finished: Receiver<()>) {
        self.held().push(finished);
    }

    /// Whether every stream this host ended is gone. Never waits.
    pub(super) fn released(&self) -> bool {
        self.held().is_empty()
    }

    /// Await [`Self::released`], for as long as it takes.
    pub(super) async fn released_soon(&self) {
        while !self.released() {
            tokio::time::sleep(RELEASE_POLL).await;
        }
    }

    /// Wait until [`Self::released`], or until `deadline`; `None` waits for
    /// as long as it takes.
    pub(super) fn wait_until(&self, deadline: Option<tokio::time::Instant>) -> bool {
        loop {
            if self.released() {
                return true;
            }
            if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                return false;
            }
            std::thread::sleep(RELEASE_POLL);
        }
    }
}

/// How a route's task ends: released through its host, then aborted.
#[derive(Debug)]
struct Ending {
    task: AbortHandle,
    /// Disconnects once the task is gone, with everything it held. Taken by
    /// the first end, so a task is registered once.
    finished: Mutex<Option<Receiver<()>>>,
    releases: Arc<Releases>,
}

impl Ending {
    fn end(&self) {
        let mut finished = self
            .finished
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Held before the abort, so no opener sees the host released while
        // this route still holds what it took. Registered under the lock, so
        // a concurrent end returns only once the route is held. The host's
        // list is locked inside this one and never the other way round.
        if let Some(finished) = finished.take() {
            self.releases.hold(finished);
        }
        drop(finished);
        self.task.abort();
    }
}

/// A route's task, ended when dropped.
#[derive(Debug)]
struct Life(Arc<Ending>);

impl Drop for Life {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// Ends its stream when dropped, from any thread: the route's task is
/// released and aborted, so a reader blocked in [`LocalStream::wait_next`]
/// reads what had arrived and then the end. Dropping it after the stream
/// ended does nothing.
#[derive(Debug)]
pub struct LocalStreamCancel(Arc<Ending>);

impl Drop for LocalStreamCancel {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// A streaming response body, read without blocking. Dropping it ends the
/// route's stream, and its host opens no other until the route lets go.
#[derive(Debug)]
pub struct LocalStream {
    chunks: mpsc::Receiver<Result<Vec<u8>, String>>,
    life: Life,
    /// The media type the route answered with, if it named one.
    content_type: Option<String>,
}

impl LocalStream {
    /// End the route's stream and wait, up to `allowance`, until it and every
    /// stream its host ended before it are gone. Returns whether they were.
    pub fn close(self, allowance: Duration) -> bool {
        let releases = Arc::clone(&self.life.0.releases);
        drop(self);
        releases.wait_until(tokio::time::Instant::now().checked_add(allowance))
    }

    pub fn try_next(&mut self) -> StreamRead {
        match self.chunks.try_recv() {
            Ok(Ok(chunk)) => StreamRead::Chunk(chunk),
            Ok(Err(reason)) => StreamRead::Failed(reason),
            Err(mpsc::error::TryRecvError::Empty) => StreamRead::Idle,
            Err(mpsc::error::TryRecvError::Disconnected) => StreamRead::Ended,
        }
    }

    /// The next read, waiting until a chunk arrives or the stream ends; it is
    /// never [`StreamRead::Idle`]. Refused inside a Tokio runtime, whose
    /// thread may be the one that must produce the chunk.
    pub fn wait_next(&mut self) -> Result<StreamRead, LocalError> {
        super::refuse_inside_runtime()?;
        Ok(match self.chunks.blocking_recv() {
            Some(Ok(chunk)) => StreamRead::Chunk(chunk),
            Some(Err(reason)) => StreamRead::Failed(reason),
            None => StreamRead::Ended,
        })
    }

    /// The next read, awaited until a chunk arrives or the stream ends; it is
    /// never [`StreamRead::Idle`]. For a caller inside a Tokio runtime.
    pub async fn next(&mut self) -> StreamRead {
        match self.chunks.recv().await {
            Some(Ok(chunk)) => StreamRead::Chunk(chunk),
            Some(Err(reason)) => StreamRead::Failed(reason),
            None => StreamRead::Ended,
        }
    }

    /// The `Content-Type` the route answered with, if it named one.
    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    /// A guard that ends this stream when dropped, from any thread.
    pub fn cancellation(&self) -> LocalStreamCancel {
        LocalStreamCancel(Arc::clone(&self.life.0))
    }
}

/// A stream request whose status has not arrived; [`Self::try_open`] never
/// waits. Dropping it abandons the request.
#[derive(Debug)]
pub struct LocalOpening {
    /// The route's status and media type, or the opener's own refusal while
    /// a stream this host ended was still held when it ran.
    status: Receiver<Result<Head, LocalError>>,
    /// Resolves once the status is sent or the route's task is gone.
    ready: tokio::sync::oneshot::Receiver<()>,
    stream: Option<LocalStream>,
}

impl LocalOpening {
    /// The answer, once its status has arrived.
    pub fn try_open(&mut self) -> Option<Result<LocalOpen, LocalError>> {
        let status = match self.status.try_recv() {
            Ok(status) => status,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(LocalError::Dropped),
        };
        Some(self.answered(status))
    }

    pub(super) fn wait(mut self, allowance: Duration) -> Result<LocalOpen, LocalError> {
        let status = match self.status.recv_timeout(allowance) {
            Ok(status) => status,
            // Dropping the opening abandons the request.
            Err(RecvTimeoutError::Timeout) => Err(LocalError::TimedOut),
            Err(RecvTimeoutError::Disconnected) => Err(LocalError::Dropped),
        };
        self.answered(status)
    }

    /// The answer, awaited. Dropping the future drops this opening, which
    /// releases its route through the host.
    pub(super) async fn opened(mut self) -> Result<LocalOpen, LocalError> {
        // Its sender goes only after the status is sent, or with the task.
        let _ = (&mut self.ready).await;
        let status = self.status.try_recv().unwrap_or(Err(LocalError::Dropped));
        self.answered(status)
    }

    fn answered(&mut self, head: Result<Head, LocalError>) -> Result<LocalOpen, LocalError> {
        let head = head?;
        if !(200..300).contains(&head.status) {
            return Ok(LocalOpen::Refused(head.status));
        }
        let mut stream = self.stream.take().ok_or(LocalError::Dropped)?;
        stream.content_type = head.content_type;
        Ok(LocalOpen::Stream(stream))
    }
}

/// What a stream's response said before its body.
#[derive(Debug)]
struct Head {
    status: u16,
    content_type: Option<String>,
}

/// Refuse a capacity no stream may have.
pub(super) fn bounded(capacity: NonZeroUsize) -> Result<(), LocalError> {
    if capacity.get() > MAX_STREAM_CHUNKS {
        return Err(LocalError::Invalid(format!(
            "a stream holds at most {MAX_STREAM_CHUNKS} unread chunks"
        )));
    }
    Ok(())
}

/// Start a streaming request on `runtime`, unless a stream this host ended
/// is still held.
pub(super) fn open(
    runtime: &Handle,
    service: AuthenticatedApiService,
    request: LocalRequest,
    capacity: NonZeroUsize,
    releases: &Arc<Releases>,
) -> Result<LocalOpening, LocalError> {
    bounded(capacity)?;
    let request = request.build()?;
    // Held from the check until the task is spawned, so a stream ending
    // meanwhile is either seen here or registered after this one starts.
    let held = releases.held();
    if !held.is_empty() {
        return Err(LocalError::Releasing);
    }
    let (head, status) = sync_channel(1);
    let (signal, ready) = tokio::sync::oneshot::channel();
    let (sender, chunks) = mpsc::channel(capacity.get());
    let (finished, ended) = sync_channel(0);
    let releases_seen = Arc::clone(releases);
    let task = runtime.spawn(async move {
        // Held for the task's whole life: dropped with it, it tells the host
        // the route's stream is gone.
        let _finished = finished;
        // A stream may have ended while this opener waited to run, and its
        // route is not gone until the runtime handles the abort, which can be
        // after this. Asking the route now would compete with it.
        if !releases_seen.released() {
            let _ = head.send(Err(LocalError::Releasing));
            let _ = signal.send(());
            return;
        }
        let response = service.call_local(request).await;
        let success = response.status().is_success();
        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let _ = head.send(Ok(Head {
            status: response.status().as_u16(),
            content_type,
        }));
        let _ = signal.send(());
        if success {
            pump(response.into_body(), sender).await;
        }
    });
    drop(held);
    Ok(LocalOpening {
        status,
        ready,
        stream: Some(LocalStream {
            content_type: None,
            chunks,
            life: Life(Arc::new(Ending {
                task: task.abort_handle(),
                finished: Mutex::new(Some(ended)),
                releases: Arc::clone(releases),
            })),
        }),
    })
}

/// Forward a stream's chunks until it ends, fails, or its reader is gone.
async fn pump(mut body: LocalBody, sender: mpsc::Sender<Result<Vec<u8>, String>>) {
    while let Some(chunk) = next_chunk(&mut body).await {
        let item = chunk
            .map(|data| data.to_vec())
            .map_err(|error| error.to_string());
        let failed = item.is_err();
        if sender.send(item).await.is_err() || failed {
            return;
        }
    }
}
