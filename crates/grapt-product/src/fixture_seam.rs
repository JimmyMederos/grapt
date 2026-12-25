//! Test-owned lifecycle seams at existing boundaries, compiled only under the
//! `handover-crash-fixture` feature beside [`crate::startup::crash_boundary`], or the
//! loopback testkit feature.
//!
//! A hold blocks at a serve boundary until EOF on the process's own stdin, then
//! continues down the unchanged path. The pipe is created at spawn and belongs to
//! this process alone, so the owning test releases it by dropping its end, and
//! the kernel releases it if that test dies. An announce writes one line to this
//! process's stderr from the decoded registration. Neither is a shutdown
//! protocol: an ordinary build has no selector, no stdin read and no line.

/// Test-kit witness agent IDs, compiled only under `loopback-provider-testkit`.
/// The shipped product never publishes or accepts them.
#[cfg(feature = "loopback-provider-testkit")]
pub(crate) const TESTKIT_AGENT_IDS: &[&str] = &["agt_dogfood_allow"];
#[cfg(not(feature = "loopback-provider-testkit"))]
pub(crate) const TESTKIT_AGENT_IDS: &[&str] = &[];

#[derive(Clone, Copy)]
pub(crate) enum HoldPoint {
    /// Before readiness is published; used only by the harness budget witness.
    ServeBeforeReady,
    /// After the configured serve window has fully elapsed, before the drain.
    ServeWindowEnd,
    /// After the handover has read and announced the registration, before it
    /// waits for retirement; used only by the order witness.
    BeforeRetirement,
    #[cfg(feature = "handover-crash-fixture")]
    ExecutionInterrupted,
}

/// Block until the test releases this process, when selected. EOF releases.
/// Input or a read error is never a release: each exits with its own code.
pub(crate) async fn hold(point: HoldPoint) {
    #[cfg(feature = "handover-crash-fixture")]
    {
        let name = match point {
            HoldPoint::ServeBeforeReady => "serve-before-ready",
            HoldPoint::ServeWindowEnd => "serve-window-end",
            HoldPoint::BeforeRetirement => "before-retirement",
            HoldPoint::ExecutionInterrupted => "execution-interrupted",
        };
        if std::env::var_os("GRAPT_FIXTURE_HOLD_AT").as_deref() == Some(std::ffi::OsStr::new(name))
        {
            if matches!(point, HoldPoint::ExecutionInterrupted) {
                use std::io::Write;
                if std::io::stderr()
                    .write_all(b"secode-fixture boundary=execution-interrupted\n")
                    .is_err()
                {
                    std::process::exit(87);
                }
            }
            match tokio::task::spawn_blocking(await_stdin_eof).await {
                Ok(StdinEnd::Eof) => {}
                Ok(StdinEnd::Input) => std::process::exit(89),
                Ok(StdinEnd::ReadError) | Err(_) => std::process::exit(88),
            }
        }
    }
    #[cfg(not(feature = "handover-crash-fixture"))]
    let _ = point;
}

/// Announce the `before-retirement` boundary with the incumbent the handover
/// decoded from the registration. A failed write exits 87 rather than letting
/// the test guess whether the boundary was reached.
pub(crate) fn announce_before_retirement(incumbent_pid: Option<u32>) {
    #[cfg(feature = "handover-crash-fixture")]
    {
        use std::io::Write;
        if std::env::var_os("GRAPT_FIXTURE_ANNOUNCE_AT").as_deref()
            == Some(std::ffi::OsStr::new("before-retirement"))
        {
            let pid = incumbent_pid.map_or_else(|| "none".to_owned(), |pid| pid.to_string());
            let line = format!("secode-fixture boundary=before-retirement incumbent_pid={pid}\n");
            let mut stderr = std::io::stderr().lock();
            if stderr
                .write_all(line.as_bytes())
                .and_then(|()| stderr.flush())
                .is_err()
            {
                std::process::exit(87);
            }
        }
    }
    #[cfg(not(feature = "handover-crash-fixture"))]
    let _ = incumbent_pid;
}

#[cfg(feature = "handover-crash-fixture")]
enum StdinEnd {
    Eof,
    Input,
    ReadError,
}

/// One byte is enough to tell EOF from input; nothing is buffered or retained.
#[cfg(feature = "handover-crash-fixture")]
fn await_stdin_eof() -> StdinEnd {
    use std::io::Read;
    let mut byte = [0_u8; 1];
    let mut stdin = std::io::stdin().lock();
    loop {
        match stdin.read(&mut byte) {
            Ok(0) => return StdinEnd::Eof,
            Ok(_) => return StdinEnd::Input,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return StdinEnd::ReadError,
        }
    }
}

/// Keep a read from reaching its snapshot for as long as the file the test
/// names exists, or until its wait is over, as a stalled disk would.
#[cfg(feature = "loopback-provider-testkit")]
pub(crate) fn hold_reads(remaining: impl Fn() -> std::time::Duration) {
    let Some(held) = std::env::var_os("GRAPT_TESTKIT_HOLD_READS") else {
        return;
    };
    let held = std::path::Path::new(&held);
    while held.exists() && !remaining().is_zero() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(feature = "loopback-provider-testkit")]
#[derive(Debug, thiserror::Error)]
pub(crate) enum StartupCommitObserverError {
    #[error("{0}")]
    Canonicalize(#[source] std::io::Error),
    #[error("startup commit run absent")]
    RunAbsent,
    #[error("invalid startup commit run")]
    InvalidRun,
    #[error("startup commit observation began after readiness")]
    AfterReadiness,
    #[error("startup commit observation cannot be created: {0}")]
    CreateMarker(#[source] std::io::Error),
    #[error("{0}")]
    CommitHook(#[from] rusqlite::Error),
}

/// Testkit-only startup commit observation, independent of journal and
/// checkpoint state.
#[cfg(feature = "loopback-provider-testkit")]
pub(crate) fn observe_startup_commits(
    root: &std::path::Path,
    store: &mut grapt_store::EventStore,
) -> Result<(), StartupCommitObserverError> {
    let Some(selected) = std::env::var_os("GRAPT_STARTUP_COMMIT_PROFILE") else {
        return Ok(());
    };
    if std::fs::canonicalize(root).map_err(StartupCommitObserverError::Canonicalize)?
        != std::fs::canonicalize(std::path::Path::new(&selected))
            .map_err(StartupCommitObserverError::Canonicalize)?
    {
        return Ok(());
    }
    let label = std::env::var("GRAPT_STARTUP_COMMIT_RUN")
        .map_err(|_| StartupCommitObserverError::RunAbsent)?;
    if !matches!(label.as_str(), "first" | "restart") {
        return Err(StartupCommitObserverError::InvalidRun);
    }
    install_commit_observer(store, &root.join(format!("startup-{label}.commits")))
}

#[cfg(feature = "loopback-provider-testkit")]
fn install_commit_observer(
    store: &mut grapt_store::EventStore,
    marker: &std::path::Path,
) -> Result<(), StartupCommitObserverError> {
    // The contract ends at readiness: work after it, such as the deferred
    // scan index build, is not startup. A stale receipt would hide every commit.
    let receipt = marker.with_file_name(crate::ready::READY_RECEIPT_FILE);
    if receipt.exists() {
        return Err(StartupCommitObserverError::AfterReadiness);
    }
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)
        .map_err(StartupCommitObserverError::CreateMarker)?;
    let mut count = 0usize;
    store.commit_hook(Some(move || {
        if receipt.exists() {
            return false;
        }
        // Fail the fixture's commit instead of losing evidence on exhaustion or I/O failure.
        if count == 256 {
            return true;
        }
        count += 1;
        file.write_all(b"C").is_err()
    }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "loopback-provider-testkit")]
    use super::*;
    #[cfg(feature = "loopback-provider-testkit")]
    use grapt_store::EventStore;

    #[cfg(feature = "loopback-provider-testkit")]
    #[test]
    fn a_checkpointed_wal_write_remains_visible_to_the_startup_commit_observer(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("startup-commit-hook-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let database = root.join("store.sqlite3");
        let marker = root.join("commits");
        let mut store = EventStore::open(&database, "startup-commit-observer")?;
        install_commit_observer(&mut store, &marker)?;
        assert_eq!(std::fs::read(&marker)?.len(), 0);
        store.elect_writer(&grapt_store::AggregateId::Session(
            "ses_startup_commit".parse()?,
        ))?;
        store
            .connection()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        let mut wal = database.as_os_str().to_os_string();
        wal.push("-wal");
        assert_eq!(std::fs::metadata(wal)?.len(), 0);
        let observed = std::fs::read(&marker)?;
        assert_eq!(observed, b"C");
        assert_ne!(
            observed.len(),
            0,
            "a checkpointed startup write must fail the zero-commit contract"
        );
        drop(store);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
