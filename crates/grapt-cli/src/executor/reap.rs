//! Killing and reaping a failed launch's child within a fixed bound. A child
//! the bound could not reap is named in the refusal, never hidden by it.
use std::future::Future;
use std::io;
use std::time::Duration;

use super::ServiceOwner;
use crate::CommandFailure;

/// How long a failed launch waits for the kernel to reap its killed child.
/// The kill is send-only (`start_kill` / `TerminateProcess`), so this bound is
/// the only wait.
pub(super) const CLEANUP_REAP_BOUND: Duration = Duration::from_secs(10);

fn kill_note(kill_error: Option<&std::io::Error>) -> String {
    match kill_error {
        Some(error) => format!("; the kill itself was refused: {error}"),
        None => String::new(),
    }
}

/// Names a child the bounded cleanup could not reap: pid, what the bound
/// observed, and the kill's own refusal if any.
fn residue_message(
    pid: Option<u32>,
    detail: &(impl std::fmt::Display + ?Sized),
    kill_error: Option<&std::io::Error>,
) -> String {
    let child = match pid {
        Some(pid) => format!("the exact child (pid {pid})"),
        None => "the exact child".to_owned(),
    };
    format!("{child} - {detail}{}", kill_note(kill_error))
}

/// `windows-spawn` has no async wait, so the listed child's reap polls
/// `try_wait` at this pace until [`bound_reap`]'s deadline.
#[cfg(windows)]
const REAP_POLL: Duration = Duration::from_millis(50);

#[derive(Debug, thiserror::Error)]
enum ReapFailure {
    #[error("it was not reaped: {0}")]
    Wait(#[source] io::Error),
    #[error("it was not reaped within its {}-second cleanup bound", CLEANUP_REAP_BOUND.as_secs())]
    TimedOut(#[source] tokio::time::error::Elapsed),
}

#[derive(Debug, thiserror::Error)]
#[error("{}", residue_message(*.pid, .failure, .kill_error.as_ref()))]
pub(super) struct ChildResidue {
    pid: Option<u32>,
    #[source]
    failure: ReapFailure,
    kill_error: Option<io::Error>,
}

/// Wait for an already-killed child's reap, cut at [`CLEANUP_REAP_BOUND`].
/// The wait is driven by the runtime (pidfd/SIGCHLD on unix), so a timed-out
/// wait leaves no thread behind for runtime shutdown to join.
pub(super) async fn bound_reap(
    pid: Option<u32>,
    kill_error: Option<io::Error>,
    wait: impl Future<Output = io::Result<std::process::ExitStatus>>,
) -> Result<std::process::ExitStatus, ChildResidue> {
    let failure = match tokio::time::timeout(CLEANUP_REAP_BOUND, wait).await {
        Ok(Ok(status)) => return Ok(status),
        Ok(Err(error)) => ReapFailure::Wait(error),
        Err(error) => ReapFailure::TimedOut(error),
    };
    Err(ChildResidue {
        pid,
        failure,
        kill_error,
    })
}

/// The listed child's reap wait: `try_wait` every [`REAP_POLL`].
#[cfg(windows)]
pub(super) async fn listed_child_wait(
    child: &mut windows_spawn::Child,
) -> io::Result<std::process::ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => tokio::time::sleep(REAP_POLL).await,
            Err(error) => return Err(error),
        }
    }
}

/// Kill and reap a failed service launch; a cleanup failure is appended to
/// the refusal, never replacing it.
pub(super) async fn reap_failed_launch(core: String, child: ServiceOwner) -> String {
    match child.reap().await {
        Ok(_) => core,
        Err(residue) => {
            format!("{core}; the spawned child's bounded cleanup failed: {residue}")
        }
    }
}

/// The same kill-and-bounded-reap for the embedded tokio child, which
/// `kill_on_drop` only backstops.
pub(super) async fn reap_embedded_failure(
    failure: CommandFailure,
    mut child: tokio::process::Child,
) -> CommandFailure {
    let pid = child.id();
    let kill_error = child.start_kill().err();
    match bound_reap(pid, kill_error, child.wait()).await {
        Ok(_) => failure,
        Err(residue) => {
            let message =
                format!("{failure}; the spawned child's bounded cleanup failed: {residue}");
            failure.with_message(message)
        }
    }
}

#[cfg(test)]
mod residue_tests {
    use super::residue_message;

    #[test]
    fn the_named_residue_carries_the_pid_the_bound_and_the_kill_refusal() {
        let kill_error = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "access denied");
        assert_eq!(
            residue_message(
                Some(4242),
                &"it was not reaped within its 10-second cleanup bound",
                Some(&kill_error)
            ),
            "the exact child (pid 4242) - it was not reaped within its 10-second cleanup bound; the kill itself was refused: access denied"
        );
        assert_eq!(
            residue_message(None, "it was not reaped: ECHILD", None),
            "the exact child - it was not reaped: ECHILD"
        );
    }

    #[test]
    fn the_named_residue_carries_the_raw_errno_refusal_shape() {
        // The kill refusal is carried verbatim, whatever its errno.
        let raw_errno = std::io::Error::other("No such process (os error 38)");
        assert_eq!(
            residue_message(
                Some(31337),
                &"it was not reaped within its 10-second cleanup bound",
                Some(&raw_errno)
            ),
            "the exact child (pid 31337) - it was not reaped within its 10-second cleanup bound; the kill itself was refused: No such process (os error 38)"
        );
    }
}

#[cfg(test)]
mod bounded_reap_tests;
