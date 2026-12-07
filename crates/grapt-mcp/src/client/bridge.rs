//! Bounded byte adapter for the existing MCP channel.
//!
//! Serialize outgoing POST acceptance, read at most two response streams, and
//! let the protocol owner handle correlation, nested requests and authority.

#[path = "bridge_notifications.rs"]
mod notifications;
#[path = "bridge_read.rs"]
mod read;

use crate::client::{
    active_time::Deadline, http::auth::CredentialState, HttpClient, HttpError, HttpReply, Incoming,
    ReconnectPolicy,
};
use crate::RequestId;
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(test)]
use tokio::io::AsyncWriteExt;
use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

pub(crate) use read::CredentialStorageRefusal;
pub use read::RemoteRead;
use read::{Failure, Inbound};

const PIPE_BYTES: usize = 64 * 1024;
const QUEUED_FRAMES: usize = 2;
const MAX_RESPONSE_STREAMS: usize = 2;

type PendingPost = Pin<Box<dyn Future<Output = Result<Post, HttpError>> + Send>>;

struct Post {
    reply: Result<HttpReply, HttpError>,
    id: Value,
    request_id: Option<RequestId>,
    deadline: Deadline,
    initialized: bool,
}

async fn post(
    client: HttpClient,
    frame: Vec<u8>,
    message: Value,
    budget: Duration,
) -> Result<Post, HttpError> {
    let id = message["id"].clone();
    let request_id = id
        .as_u64()
        .filter(|_| message.get("method").is_some())
        .map(RequestId);
    let initialized = message["method"] == "notifications/initialized";
    drop(message);
    let deadline = client.human_wait.deadline(budget)?;
    let reply = client.post(&frame, budget).await;
    Ok(Post {
        reply,
        id,
        request_id,
        deadline,
        initialized,
    })
}

/// Phase budgets supplied by the existing MCP session owner.
#[derive(Debug, Clone, Copy)]
pub struct TransportBudgets {
    pub startup: Duration,
    pub catalog: Duration,
    pub execution: Duration,
}

impl TransportBudgets {
    fn for_message(self, message: &Value) -> Duration {
        match message["method"].as_str() {
            Some("initialize" | "notifications/initialized") => self.startup,
            Some("tools/list" | "resources/list" | "resources/templates/list" | "prompts/list") => {
                self.catalog
            }
            _ => self.execution,
        }
    }
}

pub struct RemoteConnection {
    pub reader: RemoteRead,
    pub writer: WriteHalf<DuplexStream>,
    pub task: RemoteTask,
    pub human_wait: crate::client::HumanWait,
}

impl std::fmt::Debug for RemoteConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteConnection").finish_non_exhaustive()
    }
}

/// Keep this guard with the owning MCP connection. Retirement/cancellation
/// aborts the actor; dropping its JoinSet aborts every response reader too.
#[derive(Debug)]
pub struct RemoteTask(JoinHandle<()>);

impl RemoteTask {
    /// Observe actor exit without acquiring the channel's I/O lock.
    pub fn abort_handle(&self) -> tokio::task::AbortHandle {
        self.0.abort_handle()
    }
}

impl Drop for RemoteTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub fn connect(
    client: HttpClient,
    budgets: TransportBudgets,
) -> Result<RemoteConnection, HttpError> {
    let runtime = tokio::runtime::Handle::try_current().map_err(|_| HttpError::RuntimeOrBudget)?;
    if [budgets.startup, budgets.catalog, budgets.execution]
        .iter()
        .any(|budget| budget.is_zero() || *budget > Duration::from_secs(24 * 3600))
    {
        return Err(HttpError::RuntimeOrBudget);
    }
    let (local, remote) = tokio::io::duplex(PIPE_BYTES);
    let (_, writer) = tokio::io::split(local);
    let (remote_reader, _) = tokio::io::split(remote);
    let (outbound, inbound) = mpsc::channel(QUEUED_FRAMES);
    let failure: Failure = Arc::new(Mutex::new(None));
    let destination = Arc::clone(&failure);
    let human_wait = client.human_wait.clone();
    let task = runtime.spawn(async move {
        // Keep the sender alive until the safe error is available to the reader.
        let outcome = run(client, remote_reader, &outbound, budgets).await;
        if let Err(error) = outcome {
            if let Ok(mut failure) = destination.lock() {
                *failure = Some(error.to_string());
            }
        }
    });
    Ok(RemoteConnection {
        reader: RemoteRead::new(inbound, failure),
        writer,
        task: RemoteTask(task),
        human_wait,
    })
}

async fn run(
    client: HttpClient,
    reader: ReadHalf<DuplexStream>,
    outbound: &mpsc::Sender<Inbound>,
    budgets: TransportBudgets,
) -> Result<(), HttpError> {
    let mut reader = BufReader::new(reader);
    let mut partial = Vec::new();
    let mut streams = JoinSet::new();
    let mut post: Option<PendingPost> = None;
    let mut notifications = JoinSet::new();
    let mut notifications_started = false;
    loop {
        let can_read = post.is_none();
        let has_post = post.is_some();
        let has_streams = !streams.is_empty();
        let has_notifications = !notifications.is_empty();
        tokio::select! {
            input = read_frame(&mut reader, &mut partial, client.frame_limit()), if can_read => {
                let Some(frame) = input? else { return Ok(()); };
                let message: Value = serde_json::from_slice(&frame).map_err(|_| HttpError::Protocol)?;
                let budget = budgets.for_message(&message);
                post = Some(Box::pin(self::post(client.clone(), frame, message, budget)));
            }
            result = async {
                match post.as_mut() {
                    Some(pending) => pending.await,
                    None => std::future::pending().await,
                }
            }, if has_post => {
                post = None;
                let Post { reply, id, request_id, deadline, initialized } = result?;
                let reply = match (reply, request_id) {
                    (Err(error), Some(id)) if error.credential_storage_refused() => {
                        deadline.timeout(outbound.send(Inbound::CredentialStorageRefusal(id)))
                            .await?.map_err(|_| HttpError::Transport)?;
                        continue;
                    }
                    // The local channel owns the request deadline and the
                    // outstanding ID. An expired POST must not tear down the
                    // session or any other stream.
                    (Err(HttpError::TimedOut), Some(_)) => continue,
                    (reply, _) => reply?,
                };
                if initialized && !notifications_started {
                    notifications_started = true;
                    notifications.spawn(notifications::listen(client.clone(), outbound.clone(), budgets.catalog, budgets.execution));
                }
                if let HttpReply::Messages(incoming) = reply {
                    // Finished tasks still occupy JoinSet entries until joined.
                    // Drain them before applying the active-stream bound.
                    while let Some(finished) = streams.try_join_next() {
                        finished.map_err(|_| HttpError::Transport)??;
                    }
                    if streams.len() >= MAX_RESPONSE_STREAMS {
                        return Err(HttpError::Protocol);
                    }
                    let client = client.clone();
                    let outbound = outbound.clone();
                    streams.spawn(async move {
                        match read_response(client, *incoming, id, outbound, deadline).await {
                            Err(HttpError::TimedOut) if request_id.is_some() => Ok(()),
                            result => result,
                        }
                    });
                }
            }
            finished = notifications.join_next(), if has_notifications => {
                match finished {
                    Some(Ok(Err(error))) if error.credential_storage_refused() => {
                        grapt_tools::diagnostics::report(format!("MCP notification stream recovery ended: {error}"));
                    }
                    Some(Ok(result)) => result?,
                    _ => return Err(HttpError::Transport),
                }
            }
            finished = streams.join_next(), if has_streams => {
                match finished {
                    Some(Ok(result)) => result?,
                    _ => return Err(HttpError::Transport),
                }
            }
        }
    }
}

/// The partial frame belongs to the actor, so cancelling this future at a
/// select boundary cannot discard bytes already consumed from the pipe.
async fn read_frame(
    reader: &mut BufReader<ReadHalf<DuplexStream>>,
    partial: &mut Vec<u8>,
    limit: usize,
) -> Result<Option<Vec<u8>>, HttpError> {
    loop {
        let available = reader.fill_buf().await.map_err(|_| HttpError::Transport)?;
        if available.is_empty() {
            return if partial.is_empty() {
                Ok(None)
            } else {
                Err(HttpError::Protocol)
            };
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.unwrap_or(available.len());
        if take > limit.saturating_sub(partial.len()) {
            return Err(HttpError::Oversized);
        }
        partial.reserve_exact(take);
        partial.extend_from_slice(&available[..take]);
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            if partial.is_empty() {
                return Err(HttpError::Protocol);
            }
            return Ok(Some(std::mem::take(partial)));
        }
    }
}

async fn read_response(
    client: HttpClient,
    mut incoming: Incoming,
    expected_id: Value,
    output: mpsc::Sender<Inbound>,
    deadline: Deadline,
) -> Result<(), HttpError> {
    let mut stream_started = tokio::time::Instant::now();
    let mut policy = ReconnectPolicy::new();
    let mut cursor = None;
    let mut retry = None;
    loop {
        let remaining = deadline.remaining()?;
        let frame = incoming.next(remaining).await;
        if let Some(id) = incoming.last_event_id() {
            cursor = Some(id.to_owned());
        }
        retry = incoming.retry_delay().or(retry);
        match frame {
            Ok(Some(frame)) => {
                let message: Value =
                    serde_json::from_slice(&frame).map_err(|_| HttpError::Protocol)?;
                let terminal = message.get("id") == Some(&expected_id)
                    && (message.get("result").is_some() || message.get("error").is_some());
                deadline
                    .timeout(output.send(frame.try_into()?))
                    .await?
                    .map_err(|_| HttpError::Transport)?;
                if terminal {
                    return Ok(());
                }
                continue;
            }
            Ok(None)
            | Err(HttpError::Transport)
            | Err(HttpError::Sse(crate::client::SseDecodeError::Truncated)) => {}
            Err(error) => return Err(error),
        }
        let Some(cursor) = cursor.as_deref().filter(|cursor| !cursor.is_empty()) else {
            return Err(HttpError::Transport);
        };
        let mut lifetime = stream_started.elapsed();
        let mut credentials = CredentialState::default();
        loop {
            let delay = policy
                .next_delay(lifetime, retry)
                .map_err(|_| HttpError::Transport)?;
            deadline.timeout(tokio::time::sleep(delay)).await?;
            let remaining = deadline.remaining()?;
            match client
                .listen(Some(cursor), remaining, &mut credentials)
                .await
            {
                Ok(resumed) => {
                    incoming = resumed;
                    stream_started = tokio::time::Instant::now();
                    break;
                }
                Err(error) if error.can_reconnect_stream() => lifetime = Duration::ZERO,
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests;
