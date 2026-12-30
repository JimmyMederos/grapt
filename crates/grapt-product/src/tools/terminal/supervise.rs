use super::*;
use std::io::{Read, Write};

pub(super) fn start(entry: Arc<Entry>, spec: ExecSpec) -> Result<(), process::SpawnFailure> {
    if entry.cancelled.load(Ordering::Acquire) {
        return Err("terminal startup was cancelled before spawn".into());
    }
    #[cfg(windows)]
    let mut spawned = process::spawn(
        &spec,
        entry
            .history
            .as_ref()
            .and_then(|history| history.observed_ms()),
    )?;
    #[cfg(not(windows))]
    let mut spawned = process::spawn(&spec)?;
    // Both native adapters acknowledge authenticated helper handoff before
    // returning. The helper now owns its pins; transcript retention must not.
    drop(spec);
    #[cfg(any(windows, target_os = "linux"))]
    {
        lock(&entry.observation).enforcement = spawned.enforcement.clone();
    }
    let control = Arc::clone(&spawned.control);
    *lock(&entry.control) = Some(Arc::clone(&control));
    let readers = std::mem::take(&mut spawned.readers);
    lock(&entry.observation).readers = readers.len();
    let (input, receiver) = mpsc::channel::<Input>(1);
    *lock(&entry.input) = Some(input);
    let writer = std::mem::replace(&mut spawned.writer, Box::new(std::io::sink()));
    let watcher = Arc::clone(&entry);
    tokio::spawn(async move {
        supervise(watcher, control).await;
    });
    spawned.disarm();
    lock(&entry.observation).writer_open = true;
    // Keeping the entry in the worker also keeps its global resource permit
    // while a platform write is blocked, even if the model's wait has expired.
    let writer_entry = Arc::clone(&entry);
    let writer_started = std::thread::Builder::new()
        .name("grapt-terminal-input".into())
        .spawn(move || write_input(&writer_entry, writer, receiver));
    if let Err(error) = writer_started {
        // No output worker has started. Close handles before clearing counts.
        drop(readers);
        let mut data = lock(&entry.observation);
        data.writer_open = false;
        data.readers = 0;
        data.pipe = PipeState::Drained;
        drop(data);
        entry.cancel();
        return Err(process::SpawnFailure::caused_by(
            format!("terminal input worker failed: {error}"),
            error,
        ));
    }
    let reader_count = readers.len();
    for (index, reader) in readers.into_iter().enumerate() {
        let reader_entry = Arc::clone(&entry);
        let started = std::thread::Builder::new()
            .name("grapt-terminal-output".into())
            .spawn(move || read_output(&reader_entry, reader));
        if let Err(error) = started {
            let mut data = lock(&entry.observation);
            data.readers = data.readers.saturating_sub(reader_count - index);
            data.pipe = PipeState::TimedOut;
            drop(data);
            entry.cancel();
            return Err(process::SpawnFailure::caused_by(
                format!("terminal output worker failed: {error}"),
                error,
            ));
        }
    }
    // A queued blocking spawn can outlive its caller or session. If cancellation
    // raced with OS startup, clear the newly installed input and request cleanup
    // before returning an uncertain effect to the existing runtime owner.
    if entry.cancelled.load(Ordering::Acquire) {
        entry.cancel();
        return Err("terminal startup was cancelled after process creation".into());
    }
    Ok(())
}

async fn supervise(entry: Arc<Entry>, control: Arc<Mutex<process::Control>>) {
    let WaitOutcome {
        observed,
        requested,
        mut failure,
    } = wait_for_exit(&entry, || poll_control(&control)).await;
    let observed = match observed {
        Some(exit) => Some(exit),
        None => stop_and_reap(&control, &mut failure).await,
    };
    lock(&entry.input).take();
    #[cfg(windows)]
    let msys_note = {
        let observed_msys = lock(&control).finish_msys_observation();
        entry
            .spec
            .environment
            .sandbox()
            .filter(|plan| !plan.git_metadata_read_only())
            .and(observed_msys)
            .and_then(|observed_msys| {
                observed
                    .as_ref()
                    .and_then(|(code, _)| sandbox::msys::failure_note(*code, observed_msys))
            })
    };
    {
        let mut data = lock(&entry.observation);
        #[cfg(windows)]
        if let Some(note) = msys_note {
            data.process_notes.push(note);
        }
        data.exit = Some(match (requested, observed.as_ref()) {
            (Some(exit), _) => exit,
            (None, Some((code, _))) => ShellTerminal::Exited(*code),
            (None, None) => ShellTerminal::Failed(
                failure
                    .as_deref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "terminal exit could not be observed".into()),
            ),
        });
        if let Some((_, Some(error))) = observed {
            failure = Some(Arc::new(CleanupFailure::Observed(error)));
        }
        if let Some(error) = failure.as_ref() {
            data.cleanup_error = Some(error.clone());
        }
    }
    entry.changed.notify_waiters();
    let drained = tokio::time::timeout(DRAIN_GRACE, async {
        loop {
            let changed = entry.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let drained = {
                let data = lock(&entry.observation);
                data.readers == 0 && !data.writer_open
            };
            if drained {
                break;
            }
            changed.await;
        }
    })
    .await;
    {
        let mut data = lock(&entry.observation);
        if drained.is_err() && data.pipe == PipeState::Open {
            data.pipe = PipeState::TimedOut;
        }
        if failure.is_none() {
            data.cleanup = CleanupState::Complete;
        }
        data.supervision.settle();
    }
    entry.persist_end().await;
    entry.changed.notify_waiters();
}

/// The input worker: deliver queued writes until cancellation, a failed
/// write or a closed queue, then close the writer and report it closed.
fn write_input(
    writer_entry: &Entry,
    mut writer: Box<dyn Write + Send>,
    mut receiver: mpsc::Receiver<Input>,
) {
    #[cfg(windows)]
    let mut tty_input = super::WindowsTtyInputNormalizer::default();
    while let Some(input) = receiver.blocking_recv() {
        if writer_entry.cancelled.load(Ordering::Acquire) {
            let _reply = input.reply.send(Err(InputWriteError::Cancelled));
            break;
        }
        #[cfg(windows)]
        let bytes = if writer_entry.spec.tty {
            tty_input.normalise(&input.bytes)
        } else {
            input.bytes
        };
        #[cfg(not(windows))]
        let bytes = input.bytes;
        let result = writer
            .write_all(&bytes)
            .and_then(|()| writer.flush())
            .map_err(InputWriteError::Write);
        let failed = result.is_err();
        let _reply = input.reply.send(result);
        if failed {
            writer_entry.cancel();
            break;
        }
    }
    drop(writer);
    lock(&writer_entry.observation).writer_open = false;
    writer_entry.changed.notify_waiters();
}

/// One output worker: append what `reader` yields until EOF, a settled pipe
/// or a failure, then close it and count it out.
fn read_output(entry: &Entry, mut reader: Box<dyn Read + Send>) {
    let mut bytes = [0_u8; 8192];
    loop {
        match reader.read(&mut bytes) {
            Ok(0) => break,
            Ok(count) => {
                let result = {
                    let mut data = lock(&entry.observation);
                    if data.pipe.is_settled() {
                        break;
                    }
                    data.output.append(&bytes[..count])
                };
                if let Err(error) = result {
                    lock(&entry.observation).cleanup_error =
                        Some(Arc::new(CleanupFailure::OutputAppend(error)));
                    entry.cancel();
                    break;
                }
                entry.changed.notify_waiters();
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            // Linux PTYs report EIO after the last slave descriptor
            // closes. Ordinary pipes never treat EIO as EOF.
            #[cfg(target_os = "linux")]
            Err(error) if entry.spec.tty && error.raw_os_error() == Some(nix::libc::EIO) => {
                break;
            }
            Err(error) => {
                let mut data = lock(&entry.observation);
                data.pipe = PipeState::TimedOut;
                data.cleanup_error = Some(Arc::new(CleanupFailure::OutputRead(error)));
                break;
            }
        }
    }
    drop(reader);
    let mut data = lock(&entry.observation);
    data.readers = data.readers.saturating_sub(1);
    if data.readers == 0 && data.pipe == PipeState::Open {
        data.pipe = PipeState::Drained;
    }
    drop(data);
    entry.changed.notify_waiters();
}

/// How the supervision wait for the process ended.
struct WaitOutcome {
    /// The exit code and cleanup error the control observed.
    observed: Option<process::ExitObservation>,
    /// The ending requested by cancellation or the lifetime bound.
    requested: Option<ShellTerminal>,
    failure: Option<Arc<CleanupFailure>>,
}

/// Poll the process until it exits, the run is cancelled, its lifetime
/// expires or observation fails.
async fn wait_for_exit<F>(entry: &Entry, mut poll: impl FnMut() -> F) -> WaitOutcome
where
    F: std::future::Future<Output = Result<Option<process::ExitObservation>, ObservationError>>,
{
    let lifetime = tokio::time::sleep(Duration::from_millis(entry.spec.timeout_ms));
    tokio::pin!(lifetime);
    let mut requested = None;
    let mut failure = None;
    const FALLBACK: Duration = Duration::from_millis(50);
    let mut next_poll = tokio::time::Instant::now();
    let mut interval = FALLBACK;
    let mut drained = false;
    let observed = loop {
        if entry.cancelled.load(Ordering::Acquire) {
            requested = Some(ShellTerminal::Cancelled);
            break None;
        }
        let changed = entry.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        // Only EOF warrants an extra poll. Ordinary output must neither trigger
        // process queries nor postpone the fallback for inherited open pipes.
        let eof = !drained && lock(&entry.observation).readers == 0;
        if eof || tokio::time::Instant::now() >= next_poll {
            match poll().await {
                Ok(Some(exit)) => break Some(exit),
                Ok(None) => (),
                Err(error) => {
                    failure = Some(Arc::new(CleanupFailure::Poll(error)));
                    break None;
                }
            }
            if eof {
                drained = true;
                // EOF can just precede exit, or the command can close its
                // streams and keep running. Back off after the initial race.
                interval = Duration::from_millis(5);
            }
            next_poll = tokio::time::Instant::now() + interval;
            interval = (interval * 2).min(FALLBACK);
        }
        tokio::select! {
            biased;
            () = &mut lifetime => { requested = Some(ShellTerminal::TimedOut); break None; }
            () = entry.cancel.notified() => (),
            () = tokio::time::sleep_until(next_poll) => (),
            () = changed, if !drained => (),
        }
    };
    WaitOutcome {
        observed,
        requested,
        failure,
    }
}

async fn poll_control(
    control: &Arc<Mutex<process::Control>>,
) -> Result<Option<process::ExitObservation>, ObservationError> {
    let control = Arc::clone(control);
    Ok(tokio::task::spawn_blocking(move || lock(&control).poll())
        .await
        .map_err(ObservationError::Task)??)
}

/// Stop the process and wait, within the settle bound, for its exit to be
/// confirmed. A stop or confirmation failure replaces `failure`.
async fn stop_and_reap(
    control: &Arc<Mutex<process::Control>>,
    failure: &mut Option<Arc<CleanupFailure>>,
) -> Option<process::ExitObservation> {
    let owner = Arc::clone(control);
    let stopped = tokio::task::spawn_blocking(move || lock(&owner).cancel()).await;
    match stopped {
        Ok(Ok(())) => (),
        Ok(Err(error)) => *failure = Some(Arc::new(CleanupFailure::Control(error))),
        Err(error) => *failure = Some(Arc::new(CleanupFailure::CancelTask(error))),
    }
    #[cfg(target_os = "linux")]
    let mut escalation = Some(tokio::time::Instant::now() + Duration::from_secs(1));
    let reaped = tokio::time::timeout(STOP_SETTLE_BOUND, async {
        loop {
            match poll_control(control).await {
                Ok(Some(exit)) => return Ok(exit),
                Ok(None) => (),
                Err(error) => return Err(error),
            }
            #[cfg(target_os = "linux")]
            if escalation.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                escalation = None;
                let owner = Arc::clone(control);
                match tokio::task::spawn_blocking(move || lock(&owner).force_sandbox_stop()).await {
                    Ok(Ok(())) => (),
                    Ok(Err(error)) => *failure = Some(Arc::new(CleanupFailure::Control(error))),
                    Err(error) => *failure = Some(Arc::new(CleanupFailure::SandboxStopTask(error))),
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    match reaped {
        Ok(Ok(exit)) => Some(exit),
        Ok(Err(error)) => {
            if failure.is_none() {
                *failure = Some(Arc::new(CleanupFailure::Poll(error)));
            }
            None
        }
        Err(error) => {
            *failure = Some(Arc::new(CleanupFailure::ReapTimeout(error)));
            None
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ObservationError {
    #[error("terminal observation task failed: {0}")]
    Task(#[source] tokio::task::JoinError),
    #[error("{0}")]
    Control(#[from] process::ControlError),
}

impl TerminalRegistry {
    pub(crate) fn shell_owners(&self) -> Arc<crate::process_control::ShellOwners> {
        Arc::clone(&self.shells)
    }

    pub(crate) async fn run_helper_owned<T, E, F, Fut>(
        &self,
        session: SessionId,
        work: F,
    ) -> Result<T, crate::process_control::ShellRunError<E>>
    where
        T: Send + 'static,
        E: std::error::Error + Send + 'static,
        F: FnOnce(crate::process_control::ShellControl) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T, E>> + Send + 'static,
    {
        self.shells.run_helper_owned(session, work).await
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn eof_wakes_the_exit_poll_once_then_backs_off() -> Result<(), Box<dyn std::error::Error>> {
    let registry = TerminalRegistry::default();
    let entry = tests::waiting_entry(&registry, std::path::Path::new("."))?;
    lock(&entry.observation).readers = 1;
    let start = tokio::time::Instant::now();
    let mut polls = Vec::new();
    let wait = wait_for_exit(&entry, || {
        polls.push(start.elapsed().as_millis());
        assert!(polls.len() <= 7, "excessive exit polling: {polls:?}");
        std::future::ready(Ok(None))
    });
    let events = async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        entry.changed.notify_waiters();
        tokio::time::sleep(Duration::from_millis(10)).await;
        read_output(&entry, Box::new(std::io::empty()));
        tokio::time::sleep(Duration::from_millis(140)).await;
        entry.cancel();
    };
    let (outcome, ()) = tokio::join!(wait, events);
    assert_eq!(polls, [0, 20, 25, 35, 55, 95, 145]);
    assert!(matches!(outcome.requested, Some(ShellTerminal::Cancelled)));
    Ok(())
}
