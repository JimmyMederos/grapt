//! Test-owned lifecycle seams at existing boundaries, compiled only under the
//! `handover-crash-fixture` feature beside `handover::crash_boundary`, or the
//! loopback testkit feature.
//!
//! A hold blocks at a serve boundary until EOF on the process's own stdin, then
//! continues down the unchanged path. The pipe is created at spawn and belongs to
//! this process alone, so the owning test releases it by dropping its end, and
//! the kernel releases it if that test dies. An announce writes one line to this
//! process's stderr from the decoded registration. Neither is a shutdown
//! protocol: an ordinary build has no selector, no stdin read and no line.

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

/// Only testkit builds read `GRAPT_TEST_CATALOG_ROOT`. A normal server always
/// walks through the filesystem root, regardless of Git's ambient discovery ceilings.
pub(crate) fn catalog_ceiling(
    service_root: &std::path::Path,
) -> Result<Option<std::path::PathBuf>, String> {
    #[cfg(feature = "loopback-provider-testkit")]
    {
        let Some(raw) = std::env::var_os("GRAPT_TEST_CATALOG_ROOT") else {
            return Ok(None);
        };
        let path = std::path::PathBuf::from(raw);
        if !path.is_absolute() || path.as_os_str().len() > 4096 {
            return Err("catalog fixture root must be a bounded absolute path".into());
        }
        let root = std::fs::canonicalize(path).map_err(|error| {
            format!(
                "catalog fixture root cannot be resolved: {:?}",
                error.kind()
            )
        })?;
        let service = std::fs::canonicalize(service_root).map_err(|error| {
            format!(
                "catalog fixture service cannot be resolved: {:?}",
                error.kind()
            )
        })?;
        if !service.starts_with(&root) {
            return Err("catalog fixture root does not contain the service".into());
        }
        Ok(Some(root))
    }
    #[cfg(not(feature = "loopback-provider-testkit"))]
    {
        let _ = service_root;
        Ok(None)
    }
}

/// Resolve the isolation boundary in the source's own spelling. An aliased
/// root must not erase a `.grapt` component that itself aliases a plain dir.
pub(crate) fn catalog_ceiling_spelling<'a>(
    path: &'a std::path::Path,
    root: &std::path::Path,
    max_ancestors: usize,
) -> Result<&'a std::path::Path, String> {
    let mut relative = path;
    for ancestor in path.ancestors().skip(1).take(max_ancestors) {
        let canonical = std::fs::canonicalize(ancestor)
            .map_err(|error| format!("fixture spelling cannot be resolved: {:?}", error.kind()))?;
        if canonical == root {
            // Keep the outermost matching spelling, including `.grapt/..`
            // components between equivalent spellings of the same boundary.
            relative = path
                .strip_prefix(ancestor)
                .map_err(|_| "fixture spelling has no source suffix")?;
        }
    }
    Ok(relative)
}

/// Testkit-only startup commit observation, independent of journal and
/// checkpoint state.
#[cfg(feature = "loopback-provider-testkit")]
pub(crate) fn observe_startup_commits(
    root: &std::path::Path,
    store: &mut grapt_store::EventStore,
) -> Result<(), String> {
    let Some(selected) = std::env::var_os("GRAPT_STARTUP_COMMIT_PROFILE") else {
        return Ok(());
    };
    if std::fs::canonicalize(root).map_err(|e| e.to_string())?
        != std::fs::canonicalize(std::path::Path::new(&selected)).map_err(|e| e.to_string())?
    {
        return Ok(());
    }
    let label =
        std::env::var("GRAPT_STARTUP_COMMIT_RUN").map_err(|_| "startup commit run absent")?;
    if !matches!(label.as_str(), "first" | "restart") {
        return Err("invalid startup commit run".into());
    }
    install_commit_observer(store, &root.join(format!("startup-{label}.commits")))
}

#[cfg(feature = "loopback-provider-testkit")]
fn install_commit_observer(
    store: &mut grapt_store::EventStore,
    marker: &std::path::Path,
) -> Result<(), String> {
    // The contract ends at readiness: work after it, such as the deferred
    // scan index build, is not startup. A stale receipt would hide every commit.
    let receipt = marker.with_file_name(crate::ready::READY_RECEIPT_FILE);
    if receipt.exists() {
        return Err("startup commit observation began after readiness".into());
    }
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)
        .map_err(|e| format!("startup commit observation cannot be created: {e}"))?;
    let mut count = 0usize;
    store
        .commit_hook(Some(move || {
            if receipt.exists() {
                return false;
            }
            // Fail the fixture's commit instead of losing evidence on exhaustion or I/O failure.
            if count == 256 {
                return true;
            }
            count += 1;
            file.write_all(b"C").is_err()
        }))
        .map_err(|e| e.to_string())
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
