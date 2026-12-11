//! Workspace language servers owned by the service, with bounded request queues.
use super::{config, protocol, Context, Document};
use crate::dogfood::hooks::helper::{self, HelperError};
use crate::dogfood::shell_environment::{configured_program, Environment, EnvironmentError};
use grapt_runtime::ToolCancellation;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

const MAX_SERVERS: usize = 8;
const IDLE: Duration = Duration::from_secs(30);
const SHUTDOWN: Duration = Duration::from_secs(1);
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(9);
const MAX_LIFETIME: Duration = Duration::from_secs(30 * 60);

pub(in crate::dogfood::tools) struct Pool {
    workers: Mutex<Option<Vec<(Launch, Worker)>>>,
    idle: Duration,
}

impl Default for Pool {
    fn default() -> Self {
        Self {
            workers: Mutex::new(Some(Vec::new())),
            idle: IDLE,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Launch {
    root: PathBuf,
    program: PathBuf,
    argv: Vec<String>,
    environment: Environment,
    initialization: Value,
}

impl Launch {
    pub(super) fn resolve(
        root: &Path,
        service: &Path,
        credentials: &[String],
        entry: &config::Entry,
    ) -> Result<Self, ProcessError> {
        let environment =
            Environment::for_configured_command(service, root, credentials, &entry.environment)?;
        let program = entry.command.first().ok_or(ProcessError::MissingCommand)?;
        let program = configured_program::resolve(program, root, &environment, "LSP")?;
        Ok(Self {
            root: root.into(),
            program,
            argv: entry.command.clone(),
            environment,
            initialization: entry.initialization.clone(),
        })
    }

    pub(super) fn program_identity(&self) -> grapt_types::ProgramIdentity {
        grapt_types::ProgramIdentity::new(
            grapt_types::PathIdentity::canonical(crate::dogfood::tools::path_text(&self.program)),
            self.argv.iter().skip(1).cloned().collect(),
            grapt_types::PathIdentity::canonical(crate::dogfood::tools::path_text(&self.root)),
            self.environment.names(),
        )
    }

    async fn run(
        self,
        jobs: mpsc::Receiver<Job>,
        stop: watch::Receiver<Option<Instant>>,
        idle: Duration,
    ) -> Result<(), ProcessError> {
        let mut command = tokio::process::Command::new(&self.program);
        #[cfg(unix)]
        if let Some(program) = self
            .argv
            .first()
            .filter(|value| !Path::new(value).is_absolute())
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().arg0(program);
        }
        command
            .args(self.argv.iter().skip(1))
            .current_dir(&self.root)
            .env_clear()
            .envs(self.environment.iter())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        grapt_service::launcher_environment::scrub(command.as_std_mut());
        let (status, ()) = helper::run_with_exit_bound(
            command,
            helper::Control {
                owner: None,
                cancellation: None,
                deadline: Instant::now() + MAX_LIFETIME,
            },
            Some(SHUTDOWN),
            |stdin, stdout, stderr| async move {
                let (frames, receiver) = protocol::inbox();
                tokio::select! {
                    biased;
                    result = serve(stdin, receiver, &self, jobs, stop, idle) => result,
                    result = async {
                        protocol::read_frames(stdout, frames).await;
                        std::future::pending().await
                    } => result,
                    result = drain(stderr) => result,
                }
            },
        )
        .await?;
        if !status.success() {
            return Err(ProcessError::UnsuccessfulExit(status.code()));
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Worker {
    jobs: mpsc::Sender<Job>,
    stop: watch::Sender<Option<Instant>>,
    finished: watch::Receiver<Option<Arc<ProcessError>>>,
}

impl Worker {
    fn start(launch: Launch, idle: Duration) -> Self {
        let (jobs, incoming) = mpsc::channel(1);
        let (stop, stopping) = watch::channel(None);
        let (completion, finished) = watch::channel(None);
        tokio::spawn(async move {
            let error = launch
                .run(incoming, stopping, idle)
                .await
                .err()
                .unwrap_or(ProcessError::Closed);
            completion.send_replace(Some(Arc::new(error)));
        });
        Self {
            jobs,
            stop,
            finished,
        }
    }

    async fn outcome(&mut self) -> ProcessError {
        loop {
            if let Some(error) = self.finished.borrow_and_update().clone() {
                return ProcessError::Daemon(error);
            }
            if self.finished.changed().await.is_err() {
                return ProcessError::Closed;
            }
        }
    }
}

struct Job {
    operation: protocol::Operation,
    deadline: Instant,
    reply: oneshot::Sender<protocol::Reply>,
}

impl Pool {
    fn worker(&self, launch: Launch) -> Result<Worker, ProcessError> {
        let mut state = self
            .workers
            .lock()
            .map_err(|_| ProcessError::RegistryPoisoned)?;
        let workers = state.as_mut().ok_or(ProcessError::Closed)?;
        workers.retain(|(_, worker)| {
            let finished = worker.finished.borrow();
            match finished.as_deref() {
                None => worker.finished.has_changed().is_ok(),
                Some(error) => error.unconfirmed_cleanup().is_some(),
            }
        });
        if let Some((_, worker)) = workers.iter().find(|(key, _)| *key == launch) {
            if let Some(error) = worker.finished.borrow().as_ref() {
                return Err(ProcessError::Daemon(Arc::clone(error)));
            }
            return Ok(worker.clone());
        }
        if workers.len() >= MAX_SERVERS {
            return Err(ProcessError::AtCapacity);
        }
        let worker = Worker::start(launch.clone(), self.idle);
        workers.push((launch, worker.clone()));
        Ok(worker)
    }

    pub(in crate::dogfood::tools) async fn shutdown(&self) -> Result<(), ShutdownError> {
        let workers = self
            .workers
            .lock()
            .map_err(|_| ShutdownCause::Lock)?
            .take()
            .unwrap_or_default();
        let started = Instant::now();
        let graceful_deadline = started + SHUTDOWN;
        let completions: Vec<_> = workers
            .into_iter()
            .map(|(_, worker)| {
                worker.stop.send_replace(Some(graceful_deadline));
                worker.finished
            })
            .collect();
        tokio::time::timeout_at(started + SHUTDOWN_BUDGET, async {
            let mut failure = None;
            for mut finished in completions {
                while finished.borrow().is_none() {
                    if let Err(error) = finished.changed().await {
                        failure.get_or_insert(ShutdownCause::MissingReceipt(error));
                        break;
                    }
                }
                let settled = finished.borrow();
                if let Some(cleanup) = settled
                    .as_deref()
                    .and_then(ProcessError::unconfirmed_cleanup)
                {
                    failure.get_or_insert_with(|| ShutdownCause::Cleanup(Arc::clone(cleanup)));
                }
            }
            failure.map_or(Ok(()), Err)
        })
        .await
        .map_err(ShutdownCause::Timeout)?
        .map_err(ShutdownError::from)
    }

    pub(super) async fn request(
        &self,
        launch: Launch,
        operation: protocol::Operation,
        deadline: Instant,
        cancellation: &ToolCancellation,
    ) -> Result<Value, ProcessError> {
        let (reply, response) = oneshot::channel();
        let mut job = Job {
            operation,
            deadline,
            reply,
        };
        let exchange = async {
            let mut worker = self.worker(launch.clone())?;
            match worker.jobs.try_send(job) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => return Err(ProcessError::Busy),
                Err(mpsc::error::TrySendError::Closed(pending)) => {
                    // A dying worker still holds its slot until the contained process is reaped.
                    let _previous = worker.outcome().await;
                    job = pending;
                    worker = self.worker(launch)?;
                    worker.jobs.try_send(job).map_err(|error| match error {
                        mpsc::error::TrySendError::Full(_) => ProcessError::Busy,
                        mpsc::error::TrySendError::Closed(_) => ProcessError::Closed,
                    })?;
                }
            }
            match response.await {
                Ok(result) => result.map_err(ProcessError::Request),
                Err(_) => Err(worker.outcome().await),
            }
        };
        let mut cancellation = cancellation.clone();
        if cancellation.cancelled_by().is_some() {
            return Err(ProcessError::Cancelled);
        }
        tokio::select! {
            result = tokio::time::timeout_at(deadline, exchange) =>
                result.map_err(ProcessError::Deadline)?,
            _ = cancellation.changed() => Err(ProcessError::Cancelled),
        }
    }
}

async fn serve(
    stdin: tokio::process::ChildStdin,
    frames: protocol::Inbox,
    launch: &Launch,
    mut jobs: mpsc::Receiver<Job>,
    mut stop: watch::Receiver<Option<Instant>>,
    idle_bound: Duration,
) -> Result<(), SessionError> {
    let mut connection =
        protocol::Connection::new(stdin, frames, &launch.root, &launch.initialization)?;
    let result = tokio::select! {
        biased;
        () = wait_for_shutdown_deadline(stop.clone()) => Err(SessionError::ShutdownDeadline),
        result = serve_jobs(&mut connection, &mut jobs, &mut stop, idle_bound) => result,
    };
    jobs.close();
    if result.is_ok() || stop.borrow().is_some() || stop.has_changed().is_err() {
        while let Ok(job) = jobs.try_recv() {
            let _closed = job.reply.send(Err(protocol::RequestError::Cancelled));
        }
    }
    if result? {
        let deadline = stop.borrow().unwrap_or_else(|| Instant::now() + SHUTDOWN);
        connection.reset_budget();
        tokio::time::timeout_at(deadline, connection.shutdown())
            .await
            .map_err(SessionError::ShutdownTimeout)??;
    }
    Ok(())
}

async fn wait_for_shutdown_deadline(mut stop: watch::Receiver<Option<Instant>>) {
    let deadline = stop
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|deadline| *deadline);
    tokio::time::sleep_until(deadline.unwrap_or_else(|| Instant::now() + SHUTDOWN)).await;
}

async fn serve_jobs(
    connection: &mut protocol::Connection<'_>,
    jobs: &mut mpsc::Receiver<Job>,
    stop: &mut watch::Receiver<Option<Instant>>,
    idle_bound: Duration,
) -> Result<bool, SessionError> {
    let mut initialized = false;
    while let Some(mut job) = next_job(connection, jobs, stop, idle_bound).await? {
        if job.reply.is_closed() || job.deadline <= Instant::now() {
            continue;
        }
        connection.reset_budget();
        if !initialized {
            // Once begun, handshake bytes must be fully written or the
            // connection cannot be reused. A caller's cancellation is local.
            tokio::time::timeout(Duration::from_secs(8), connection.initialize())
                .await
                .map_err(SessionError::TimedOut)??;
            initialized = true;
        }
        if job.reply.is_closed() || job.deadline <= Instant::now() {
            continue;
        }
        let reply = {
            let cancelled = async {
                tokio::select! {
                    () = job.reply.closed() => {}
                    _ = async { drop(stop.wait_for(Option::is_some).await); } => {}
                }
            };
            tokio::pin!(cancelled);
            connection
                .execute(
                    job.operation,
                    protocol::RequestWait {
                        deadline: job.deadline,
                        cancelled: cancelled.as_mut(),
                    },
                )
                .await?
        };
        let _closed = job.reply.send(reply);
        if let Some(error) = connection.take_close_error() {
            return Err(error.into());
        }
    }
    Ok(initialized)
}

async fn next_job(
    connection: &mut protocol::Connection<'_>,
    jobs: &mut mpsc::Receiver<Job>,
    stop: &mut watch::Receiver<Option<Instant>>,
    idle_bound: Duration,
) -> Result<Option<Job>, SessionError> {
    let idle = Instant::now() + idle_bound;
    loop {
        let next = tokio::select! {
            biased;
            _ = async { drop(stop.wait_for(Option::is_some).await); } => return Ok(None),
            job = jobs.recv() => return Ok(job),
            message = tokio::time::timeout_at(idle, connection.receive_idle()) => message,
        };
        let Ok(message) = next else {
            return Ok(None);
        };
        tokio::time::timeout_at(idle, connection.unsolicited(&message?))
            .await
            .map_err(SessionError::TimedOut)??;
    }
}

async fn drain(mut stream: impl AsyncRead + Unpin) -> Result<(), SessionError> {
    let mut buffer = [0; 4096];
    loop {
        let count = stream
            .read(&mut buffer)
            .await
            .map_err(SessionError::StderrRead)?;
        if count == 0 {
            return std::future::pending().await;
        }
        // Server stderr is never retained or surfaced; noisy indexing
        // cannot consume memory or terminate an otherwise healthy session.
        tokio::task::yield_now().await;
    }
}

pub(super) async fn collect(
    context: &Context<'_>,
    entry: &config::Entry,
    documents: &[Document],
    deadline: Instant,
) -> Result<Vec<Value>, ProcessError> {
    let root = context.root.to_path_buf();
    let service = context.service.to_path_buf();
    let credentials = context.credentials.to_vec();
    let entry = entry.clone();
    let launch =
        tokio::task::spawn_blocking(move || Launch::resolve(&root, &service, &credentials, &entry))
            .await
            .map_err(ProcessError::ResolveTask)??;
    match context
        .pool
        .request(
            launch,
            protocol::Operation::Diagnostics(documents.to_vec()),
            deadline,
            context.cancellation,
        )
        .await?
    {
        Value::Array(results) => Ok(results),
        _ => Err(ProcessError::InvalidDiagnosticsResult),
    }
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood::tools) enum ProcessError {
    #[error("LSP reached its four-server/10-second call bound; remaining diagnostics unavailable")]
    ServerBudget,
    #[error("LSP command is absent; configure command argv in user settings")]
    MissingCommand,
    #[error("LSP workspace server limit reached; wait for an idle server to exit")]
    AtCapacity,
    #[error("LSP server has a request queued; retry once it completes")]
    Busy,
    #[error("LSP registry is unavailable")]
    RegistryPoisoned,
    #[error("LSP server closed")]
    Closed,
    #[error("LSP request was cancelled")]
    Cancelled,
    #[error("LSP request timed out")]
    Deadline(#[source] tokio::time::error::Elapsed),
    #[error("{0}")]
    Request(#[source] protocol::RequestError),
    #[error("LSP executable resolution task failed")]
    ResolveTask(#[source] tokio::task::JoinError),
    #[error("LSP returned an invalid diagnostics result")]
    InvalidDiagnosticsResult,
    #[error("LSP exited unsuccessfully (code {0:?})")]
    UnsuccessfulExit(Option<i32>),
    #[error("{0}")]
    Environment(#[from] EnvironmentError),
    #[error("{0}")]
    Daemon(#[source] Arc<ProcessError>),
    #[error("{0}")]
    Helper(#[from] HelperError<SessionError>),
}

impl ProcessError {
    fn unconfirmed_cleanup(
        &self,
    ) -> Option<&Arc<crate::dogfood::process_control::ShellCleanupError>> {
        if let Self::Helper(
            HelperError::Cleanup(cleanup)
            | HelperError::SpawnWithUnconfirmedCleanup { cleanup, .. },
        ) = self
        {
            return Some(cleanup);
        }
        None
    }
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood::tools) enum SessionError {
    #[error("LSP stderr read failed")]
    StderrRead(#[source] std::io::Error),
    #[error("LSP request timed out")]
    TimedOut(#[source] tokio::time::error::Elapsed),
    #[error("LSP shutdown did not complete")]
    ShutdownTimeout(#[source] tokio::time::error::Elapsed),
    #[error("LSP exchange exceeded the shutdown deadline")]
    ShutdownDeadline,
    #[error("{0}")]
    Protocol(#[from] protocol::ProtocolError),
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ShutdownError(#[from] ShutdownCause);

#[derive(Debug, thiserror::Error)]
enum ShutdownCause {
    #[error("LSP registry unavailable during shutdown")]
    Lock,
    #[error("LSP daemon did not report its shutdown outcome")]
    MissingReceipt(#[source] watch::error::RecvError),
    #[error("LSP daemon cleanup is unconfirmed")]
    Cleanup(#[source] Arc<crate::dogfood::process_control::ShellCleanupError>),
    #[error("LSP daemon shutdown exceeded its allowance")]
    Timeout(#[source] tokio::time::error::Elapsed),
}

#[cfg(test)]
mod tests;
