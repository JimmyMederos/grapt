//! macOS group cleanup while Control still reserves the unreaped leader PID.
//! Modified: bounded trusted ps census, group-only signals, and no successful cleanup
//! claim until a complete census contains no live member of the owned group.
use nix::errno::Errno;

const MAX_CENSUS_BYTES: usize = 1024 * 1024;
const MAX_CENSUS_ROWS: usize = 32_768;

#[derive(Debug, thiserror::Error)]
pub(crate) enum MacCensusError {
    #[error("terminal group census exceeds 1 MiB")]
    TooManyBytes,
    #[error("terminal group census is not UTF-8")]
    BadEncoding(#[source] std::str::Utf8Error),
    #[error("terminal group census exceeds 32768 rows")]
    TooManyRows,
    #[error("terminal group census has an invalid identity")]
    BadIdentity,
    #[error("terminal group census has an invalid identity")]
    BadIdentityNumber(#[source] std::num::ParseIntError),
    #[error("terminal group census has no state")]
    MissingState,
    #[error("terminal group census has malformed fields")]
    MalformedFields,
    #[error("terminal census did not contain the reserved group leader")]
    MissingLeader,
    #[error("terminal cleanup needs a private positive group")]
    NonPrivateTerminal,
    #[error("terminal group cleanup failed: {0}")]
    SignalGroup(#[source] Errno),
    #[error("terminal group cleanup denied while live members remain")]
    Denied,
    #[error("terminal group still has live members after cleanup")]
    LiveMembers,
    #[cfg(target_os = "macos")]
    #[error("terminal census unavailable: {0}")]
    TerminalProbeSpawn(#[source] std::io::Error),
    #[cfg(target_os = "macos")]
    #[error("terminal census has no pipe")]
    TerminalPipeMissing,
    #[cfg(target_os = "macos")]
    #[error("terminal census pipe unavailable: {0}")]
    TerminalPipeUnavailable(#[source] Errno),
    #[cfg(target_os = "macos")]
    #[error("terminal census pipe could not be bounded: {0}")]
    TerminalPipeUnbounded(#[source] Errno),
    #[cfg(target_os = "macos")]
    #[error("terminal census read failed: {0}")]
    TerminalProbeRead(#[source] std::io::Error),
    #[cfg(target_os = "macos")]
    #[error("terminal census wait failed: {0}")]
    TerminalProbeWait(#[source] std::io::Error),
    #[cfg(target_os = "macos")]
    #[error("terminal census command failed")]
    TerminalProbeFailed,
    #[cfg(target_os = "macos")]
    #[error("terminal census exceeded its 500 ms observation bound")]
    TerminalProbeDeadline,
    #[cfg(target_os = "macos")]
    #[error("command process group exceeds platform identity bounds")]
    CommandGroupBounds(#[source] std::num::TryFromIntError),
    #[cfg(target_os = "macos")]
    #[error("command group observation requires a private positive group")]
    NonPrivateCommand,
    #[cfg(target_os = "macos")]
    #[error("command group cleanup exceeded its observation deadline")]
    CommandDeadline,
    #[cfg(target_os = "macos")]
    #[error("command group census unavailable: {0}")]
    CommandProbeSpawn(#[source] std::io::Error),
    #[cfg(target_os = "macos")]
    #[error("command group census has no pipe")]
    CommandPipeMissing,
    #[cfg(target_os = "macos")]
    #[error("command group census read failed: {0}")]
    CommandProbeRead(#[source] std::io::Error),
    #[cfg(target_os = "macos")]
    #[error("command group census exceeds 1 MiB")]
    CommandProbeTooLarge,
    #[cfg(target_os = "macos")]
    #[error("command group census wait failed: {0}")]
    CommandProbeWait(#[source] std::io::Error),
    #[cfg(target_os = "macos")]
    #[error("command group census command failed")]
    CommandProbeFailed,
    #[cfg(target_os = "macos")]
    #[error("command group census exceeded its observation bound")]
    CommandProbeTimeout(#[source] tokio::time::error::Elapsed),
    #[cfg(target_os = "macos")]
    #[error("{reason}; census probe cleanup unconfirmed: kill={killed:?}, reap={reaped:?}")]
    ProbeCleanup {
        #[source]
        reason: Box<MacCensusError>,
        killed: std::io::Result<()>,
        reaped: Result<std::io::Result<std::process::ExitStatus>, tokio::time::error::Elapsed>,
    },
}

fn parse(bytes: &[u8], group: i32) -> Result<bool, MacCensusError> {
    if bytes.len() > MAX_CENSUS_BYTES {
        return Err(MacCensusError::TooManyBytes);
    }
    let text = std::str::from_utf8(bytes).map_err(MacCensusError::BadEncoding)?;
    let mut live = false;
    let mut leader = false;
    for (index, line) in text.lines().enumerate() {
        if index >= MAX_CENSUS_ROWS {
            return Err(MacCensusError::TooManyRows);
        }
        let mut fields = line.split_whitespace();
        let mut number = || {
            let number: i32 = fields
                .next()
                .ok_or(MacCensusError::BadIdentity)?
                .parse()
                .map_err(MacCensusError::BadIdentityNumber)?;
            if number < 0 {
                return Err(MacCensusError::BadIdentity);
            }
            Ok(number)
        };
        let pid = number()?;
        let pgid = number()?;
        let state = fields.next().ok_or(MacCensusError::MissingState)?;
        if state.len() > 32 || fields.next().is_some() {
            return Err(MacCensusError::MalformedFields);
        }
        if pgid == group {
            leader |= pid == group;
            live |= !state.starts_with('Z');
        }
    }
    if !leader {
        return Err(MacCensusError::MissingLeader);
    }
    Ok(live)
}

fn cleanup(
    group: i32,
    mut signal_group: impl FnMut(i32) -> Result<(), Errno>,
    mut census: impl FnMut(i32) -> Result<bool, MacCensusError>,
) -> Result<(), MacCensusError> {
    if group <= 1 {
        return Err(MacCensusError::NonPrivateTerminal);
    }
    // Each census has a half-second observation bound. The unreaped leader
    // reserves the group identity; individual member PIDs are never signalled.
    for _ in 0..4 {
        let denied = match signal_group(group) {
            Ok(()) => false,
            Err(Errno::EPERM) => true,
            Err(Errno::ESRCH) => return Ok(()),
            Err(error) => return Err(MacCensusError::SignalGroup(error)),
        };
        if !census(group)? {
            return Ok(());
        }
        if denied {
            return Err(MacCensusError::Denied);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Err(MacCensusError::LiveMembers)
}

#[cfg(target_os = "macos")]
pub(crate) fn cancel(group: i32) -> Result<(), MacCensusError> {
    cleanup(
        group,
        |group| {
            nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(group),
                nix::sys::signal::Signal::SIGKILL,
            )
        },
        |group| parse(&census()?, group),
    )
}

#[cfg(target_os = "macos")]
fn census() -> Result<Vec<u8>, MacCensusError> {
    use nix::fcntl::{fcntl, FcntlArg, OFlag};
    use std::io::{ErrorKind, Read};
    use std::process::{Child, Command, Stdio};
    struct Probe(Child);
    impl Drop for Probe {
        fn drop(&mut self) {
            if self.0.kill().is_ok() {
                let _result = self.0.wait();
            }
        }
    }
    // The probe owns only its trusted ps child, never a terminal member.
    // Read just PID, group and state; argv and environment are never inspected.
    let mut probe = Probe(
        Command::new("/bin/ps")
            .args(["-A", "-o", "pid=,pgid=,stat="])
            .current_dir("/")
            .env_clear()
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(MacCensusError::TerminalProbeSpawn)?,
    );
    let mut output = probe
        .0
        .stdout
        .take()
        .ok_or(MacCensusError::TerminalPipeMissing)?;
    let flags =
        fcntl(&output, FcntlArg::F_GETFL).map_err(MacCensusError::TerminalPipeUnavailable)?;
    fcntl(
        &output,
        FcntlArg::F_SETFL(OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK),
    )
    .map_err(MacCensusError::TerminalPipeUnbounded)?;
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    let mut eof = false;
    for _ in 0..50 {
        for _ in 0..=MAX_CENSUS_BYTES / buffer.len() {
            match output.read(&mut buffer) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(count) => {
                    if bytes.len() + count > MAX_CENSUS_BYTES {
                        return Err(MacCensusError::TooManyBytes);
                    }
                    bytes.extend_from_slice(&buffer[..count]);
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => (),
                Err(error) => return Err(MacCensusError::TerminalProbeRead(error)),
            }
        }
        if let Some(status) = probe
            .0
            .try_wait()
            .map_err(MacCensusError::TerminalProbeWait)?
        {
            if !status.success() {
                return Err(MacCensusError::TerminalProbeFailed);
            }
            if eof {
                return Ok(bytes);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Err(MacCensusError::TerminalProbeDeadline)
}

/// Observe exit without releasing the leader's identity before the final census.
#[cfg(target_os = "macos")]
pub(crate) async fn root_exited(child: &tokio::process::Child) -> std::io::Result<()> {
    use rustix::process::{waitid, Pid, WaitId, WaitIdOptions};
    let pid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(Pid::from_raw)
        .ok_or_else(|| std::io::Error::other("command leader identity is unavailable"))?;
    loop {
        // Scope `WaitidStatus` (which contains a raw pointer on macOS) strictly before `.await`.
        let exited = {
            match waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            )
            .map_err(std::io::Error::from)?
            {
                Some(status)
                    if status.exit_status().is_some() || status.terminating_signal().is_some() =>
                {
                    Some(Ok(()))
                }
                Some(_) => Some(Err(std::io::Error::other(
                    "command exit observation was not terminal",
                ))),
                None => None,
            }
        };
        if let Some(result) = exited {
            return result;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// The caller keeps the owned group leader unreaped until this census completes.
#[cfg(target_os = "macos")]
pub(crate) async fn group_running(
    group: u32,
    deadline: tokio::time::Instant,
) -> Result<bool, MacCensusError> {
    let group = i32::try_from(group).map_err(MacCensusError::CommandGroupBounds)?;
    if group <= 1 {
        return Err(MacCensusError::NonPrivateCommand);
    }
    let bytes = census_async(deadline).await?;
    let running = parse(&bytes, group)?;
    if tokio::time::Instant::now() >= deadline {
        return Err(MacCensusError::CommandDeadline);
    }
    Ok(running)
}

#[cfg(target_os = "macos")]
async fn census_async(deadline: tokio::time::Instant) -> Result<Vec<u8>, MacCensusError> {
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::process::Command;
    use tokio::time::{timeout, timeout_at, Instant};

    if Instant::now() >= deadline {
        return Err(MacCensusError::CommandDeadline);
    }
    // Fixed trusted executable and fields only: never inspect command content.
    let mut probe = Command::new("/bin/ps")
        .args(["-A", "-o", "pid=,pgid=,stat="])
        .current_dir("/")
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(MacCensusError::CommandProbeSpawn)?;
    let observed = timeout_at(
        deadline.min(Instant::now() + Duration::from_millis(500)),
        async {
            let output = probe
                .stdout
                .take()
                .ok_or(MacCensusError::CommandPipeMissing)?;
            let mut bytes = Vec::new();
            output
                .take(MAX_CENSUS_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(MacCensusError::CommandProbeRead)?;
            if bytes.len() > MAX_CENSUS_BYTES {
                return Err(MacCensusError::CommandProbeTooLarge);
            }
            let status = probe
                .wait()
                .await
                .map_err(MacCensusError::CommandProbeWait)?;
            if !status.success() {
                return Err(MacCensusError::CommandProbeFailed);
            }
            Ok(bytes)
        },
    )
    .await
    .map_err(MacCensusError::CommandProbeTimeout)
    .and_then(|result| result);
    match observed {
        Ok(bytes) => Ok(bytes),
        Err(reason) => {
            // Also reap a failed or timed-out probe; kill_on_drop is only a backstop.
            let killed = probe.start_kill();
            let reaped = timeout(Duration::from_millis(500), probe.wait()).await;
            match (killed, reaped) {
                (Ok(()), Ok(Ok(_))) => Err(reason),
                (killed, reaped) => Err(MacCensusError::ProbeCleanup {
                    reason: Box::new(reason),
                    killed,
                    reaped,
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{cleanup, parse, MacCensusError};
    use nix::errno::Errno;

    #[test]
    fn denied_group_cleanup_requires_a_complete_census_without_live_members(
    ) -> Result<(), MacCensusError> {
        cleanup(10, |_| Err(Errno::EPERM), |_| parse(b"10 10 Z\n", 10))?;
        let mut snapshots = 0;
        let mut signals = 0;
        cleanup(
            10,
            |group| {
                assert_eq!(group, 10, "only the reserved group may be signalled");
                signals += 1;
                Ok(())
            },
            |_| {
                snapshots += 1;
                parse(
                    if snapshots == 1 {
                        b"10 10 Z\n11 10 S\n"
                    } else {
                        b"10 10 Z\n"
                    },
                    10,
                )
            },
        )?;
        assert_eq!(signals, 2);
        assert!(cleanup(
            10,
            |_| Err(Errno::EPERM),
            |_| Err(MacCensusError::MissingLeader)
        )
        .is_err());
        assert!(cleanup(
            10,
            |_| Err(Errno::EPERM),
            |_| parse(b"10 10 Z\n11 10 S\n", 10)
        )
        .is_err());
        assert!(cleanup(10, |_| Ok(()), |_| parse(b"10 10 Z\n11 10 S\n", 10)).is_err());
        assert!(parse(b"11 10 S\n", 10).is_err());
        assert!(parse(b"10 10\n", 10).is_err());
        Ok(())
    }
}
