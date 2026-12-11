//! Test-owned lifecycle seams at existing boundaries, compiled only under the
//! `handover-crash-fixture` feature beside `handover::crash_boundary`.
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
