//! Bounded execution of Linux `systemctl` helper commands without fixed-interval polling.

use crate::supervisor::validation::CommandEnvironment as _;
use std::io::{ErrorKind, Read as _};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::Duration;

// Allow ten seconds for the shared user manager under parallel containment load.
// systemctl has no descendants with --no-pager.
pub(super) fn bounded_command_output(command: Command) -> std::io::Result<Output> {
    bounded_command_output_within(command, Duration::from_millis(10_000))
}

pub(super) fn bounded_command_output_within(
    command: Command,
    wait: Duration,
) -> std::io::Result<Output> {
    bounded_command_output_capped(command, wait, 4096)
}

/// Run `command` under `wait`, capturing at most `max_bytes` of stdout.
///
/// Stdout uses a connected `UnixStream` pair with `SO_RCVTIMEO` bounded to the
/// remaining deadline on the calling thread: child exit wakes `read()` with
/// EOF immediately without fixed-interval polling, a descendant holding stdout
/// open times out cleanly at `deadline` with zero detached reader threads or
/// leaked descriptors, and every failure kills and reaps the child.
pub(super) fn bounded_command_output_capped(
    mut command: Command,
    wait: Duration,
    max_bytes: u64,
) -> std::io::Result<Output> {
    let Some(deadline) = tokio::time::Instant::now().checked_add(wait) else {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "systemctl allowance overflows the clock",
        ));
    };
    let (mut reader, writer) = UnixStream::pair()?;
    let spawned = command
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .stderr(Stdio::null())
        .spawn_with_required_environment();
    // `command` owns this side's copy of the write descriptor; drop it before
    // reading so EOF reflects only the child tree's descriptors.
    drop(command);
    let mut child = spawned?;

    let stdout = match read_bounded_stdout(&mut reader, &mut child, deadline, max_bytes) {
        Ok(stdout) => stdout,
        Err(error) => {
            drop(reader);
            if !matches!(child.try_wait(), Ok(Some(_))) {
                kill_and_reap(&mut child);
            }
            return Err(error);
        }
    };
    drop(reader);

    let status = match finish_child_exit(&mut child, deadline) {
        Ok(status) => status,
        Err(error) => {
            kill_and_reap(&mut child);
            return Err(error);
        }
    };
    Ok(Output {
        status,
        stdout,
        stderr: Vec::new(),
    })
}

fn allowance_exhausted() -> std::io::Error {
    std::io::Error::new(ErrorKind::TimedOut, "systemctl allowance exhausted")
}

fn remaining_until(deadline: tokio::time::Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(tokio::time::Instant::now())
        .filter(|remaining| !remaining.is_zero())
}

fn read_bounded_stdout(
    reader: &mut UnixStream,
    child: &mut Child,
    deadline: tokio::time::Instant,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    let mut stdout = Vec::new();
    let mut chunk = [0u8; 4096];
    let cap = max_bytes.saturating_add(1);
    loop {
        let Some(left) = remaining_until(deadline) else {
            return Err(allowance_exhausted());
        };
        // Cap each SO_RCVTIMEO slice to 200 ms so Linux's coarse timer wheel
        // stays in level 0 (<= ~4 ms granularity instead of ~380 ms on 10 s).
        reader.set_read_timeout(Some(left.min(Duration::from_millis(200))))?;
        let space = usize::try_from(cap.saturating_sub(stdout.len() as u64)).unwrap_or(chunk.len());
        let to_read = chunk.len().min(space);
        match reader.read(&mut chunk[..to_read]) {
            Ok(0) => {
                if remaining_until(deadline).is_none() {
                    return Err(allowance_exhausted());
                }
                return Ok(stdout);
            }
            Ok(read) => {
                stdout.extend_from_slice(&chunk[..read]);
                if stdout.len() as u64 > max_bytes {
                    if !matches!(child.try_wait(), Ok(Some(_))) {
                        kill_and_reap(child);
                    }
                    return Err(std::io::Error::new(
                        ErrorKind::InvalidData,
                        "systemctl output exceeds bound",
                    ));
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error),
        }
    }
}

fn finish_child_exit(
    child: &mut Child,
    deadline: tokio::time::Instant,
) -> std::io::Result<ExitStatus> {
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            if remaining_until(deadline).is_none() {
                return Err(allowance_exhausted());
            }
            return Ok(status);
        }
        let Some(remaining) = remaining_until(deadline) else {
            return Err(allowance_exhausted());
        };
        thread::sleep(pause.min(remaining));
        pause = (pause * 2).min(Duration::from_millis(10));
    }
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_duration_deadline_expires_immediately() -> Result<(), Box<dyn std::error::Error>> {
        let mut command = Command::new("/usr/bin/sleep");
        command.arg("30").env_clear();
        let started = tokio::time::Instant::now();
        let error = bounded_command_output_capped(command, Duration::ZERO, 4096)
            .err()
            .ok_or("zero deadline must time out")?;
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "zero deadline should not wait: {:?}",
            started.elapsed()
        );
        Ok(())
    }

    #[test]
    fn grandchild_holding_stdout_open_times_out_cleanly_without_leaking_threads(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let pid_file = tempfile::NamedTempFile::new()?;
        let pid_path = pid_file.path().to_path_buf();
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "(/usr/bin/sleep 30) & printf '%s' \"$!\" > \"$1\"; exit 0",
                "sh",
            ])
            .arg(&pid_path)
            .env_clear();

        let bound = Duration::from_millis(150);
        let started = tokio::time::Instant::now();
        let outcome = bounded_command_output_capped(command, bound, 4096);
        let elapsed = started.elapsed();

        // Clean up the background grandchild regardless of assertions below.
        if let Ok(text) = std::fs::read_to_string(&pid_path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                let _ = Command::new("/usr/bin/kill")
                    .args(["-KILL", &pid.to_string()])
                    .status();
            }
        }

        let error = outcome
            .err()
            .ok_or("grandchild holding stdout open must time out")?;
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(
            elapsed < bound + Duration::from_millis(500),
            "grandchild stdout hold exceeded bound: {elapsed:?}"
        );
        Ok(())
    }
}
