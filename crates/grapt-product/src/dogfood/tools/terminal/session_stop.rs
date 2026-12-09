//! Session-scoped cancellation with a supervisor cleanup receipt.
use super::*;

// Allow the supervisor its process-stop and I/O-drain bounds, plus a drain
// grace for queued startup and the final durable receipt.
const SESSION_STOP_BOUND: Duration = STOP_SETTLE_BOUND
    .saturating_add(DRAIN_GRACE)
    .saturating_add(DRAIN_GRACE);

pub(super) async fn stop_session(
    registry: &TerminalRegistry,
    session: &SessionId,
) -> Result<(), StopFailures> {
    let affected: Vec<_> = {
        let entries = lock(&registry.entries);
        entries
            .by_id
            .values()
            .chain(&entries.quarantine)
            .filter(|entry| &entry.session == session)
            .cloned()
            .collect()
    };
    let deadline = tokio::time::Instant::now() + SESSION_STOP_BOUND;
    // Signal every owned terminal before waiting for any one of them.
    for entry in &affected {
        entry.cancel();
    }
    let mut failures = Vec::new();
    for entry in affected {
        if let Err(reason) = await_cleanup(&entry, deadline).await {
            failures.push(StopFailure {
                operation: entry.operation.clone(),
                source: reason,
            });
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(StopFailures(failures))
    }
}

async fn await_cleanup(entry: &Entry, deadline: tokio::time::Instant) -> Result<(), CleanupError> {
    loop {
        let changed = entry.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        {
            let data = lock(&entry.observation);
            // An exit value can describe requested cancellation rather than
            // observed exit. Only the supervisor's complete cleanup is proof.
            // Startup must also return: it can still install I/O workers.
            if data.startup_settled && data.supervision.is_settled() {
                if let Some(reason) = data.observed_cleanup_error() {
                    return Err(CleanupError::Observed(reason));
                }
                if data.exit.is_some()
                    && data.pipe.is_settled()
                    && data.cleanup() == CleanupState::Complete
                    && data.end_record.is_settled()
                {
                    return Ok(());
                }
            }
        }
        if let Err(source) = tokio::time::timeout_at(deadline, changed).await {
            let data = lock(&entry.observation);
            return Err(CleanupError::TimedOut(StopTimeout {
                elapsed: source,
                failure: data.observed_cleanup_error(),
                startup_settled: data.startup_settled,
                supervision: data.supervision,
                exit_recorded: data.exit.is_some(),
                cleanup: data.cleanup(),
                readers: data.readers,
                writer_open: data.writer_open,
                end_record: data.end_record,
            }));
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum CleanupError {
    #[error("{0}")]
    Observed(#[source] Arc<CleanupFailure>),
    #[error("{0}")]
    TimedOut(#[source] StopTimeout),
}

#[derive(Debug)]
struct StopTimeout {
    elapsed: tokio::time::error::Elapsed,
    failure: Option<Arc<CleanupFailure>>,
    startup_settled: bool,
    supervision: Supervision,
    exit_recorded: bool,
    cleanup: CleanupState,
    readers: usize,
    writer_open: bool,
    end_record: EndRecord,
}

impl std::fmt::Display for StopTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "session stop could not confirm terminal startup, process, I/O and durable cleanup within {} ms (startup settled: {}, supervised: {}, exit recorded: {}, cleanup complete: {}, output readers: {}, input writer open: {}, durable end recorded: {}); cleanup remains owned by the terminal registry",
            SESSION_STOP_BOUND.as_millis(),
            self.startup_settled,
            self.supervision.is_settled(),
            self.exit_recorded,
            self.cleanup == CleanupState::Complete,
            self.readers,
            self.writer_open,
            self.end_record.is_settled(),
        )?;
        if let Some(error) = &self.failure {
            write!(f, "; {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for StopTimeout {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.failure {
            Some(error) => Some(error.as_ref()),
            None => Some(&self.elapsed),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("terminal {operation}: {source}")]
struct StopFailure {
    operation: OperationId,
    #[source]
    source: CleanupError,
}

#[derive(Debug)]
pub(in crate::dogfood) struct StopFailures(Vec<StopFailure>);

impl std::fmt::Display for StopFailures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, failure) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{failure}")?;
        }
        Ok(())
    }
}

impl std::error::Error for StopFailures {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.first().map(|failure| failure as _)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    #[tokio::test(start_paused = true)]
    async fn stop_timeout_retains_the_failure_observed_before_settlement(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir()?;
        let registry = TerminalRegistry::default();
        let session = "ses_stop_timeout".parse()?;
        let operation = OperationId::new("op_stop_timeout").ok_or("invalid operation ID")?;
        let entry = registry.reserve(
            session,
            operation,
            crate::dogfood::tools::terminal::tests::spec(scratch.path(), "echo ready", false)?,
        )?;
        lock(&entry.observation).cleanup_error = Some(Arc::new(CleanupFailure::OutputRead(
            std::io::Error::other("output read witness"),
        )));
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1);
        let error = await_cleanup(&entry, deadline)
            .await
            .err()
            .ok_or("pending terminal cleanup did not time out")?;
        assert!(matches!(&error, CleanupError::TimedOut(_)));
        assert!(error
            .to_string()
            .ends_with("; terminal output read failed: output read witness"));
        let source = error.source().and_then(|source| source.source());
        assert!(source.is_some_and(|source| source.is::<CleanupFailure>()));
        let io = source
            .and_then(|source| source.source())
            .and_then(|cause| cause.downcast_ref::<std::io::Error>());
        assert!(io.is_some_and(|error| error.to_string() == "output read witness"));
        Ok(())
    }
}
