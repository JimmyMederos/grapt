//! Bounded execution of Linux `systemctl` helper commands without fixed-interval polling.

use crate::supervisor::validation::CommandEnvironment as _;
use std::io::Read as _;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

type PipeState = (Mutex<Option<std::io::Result<Vec<u8>>>>, Condvar);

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
/// Waiting on stdout pipe EOF through a condvar wakes immediately on child
/// exit instead of polling on a fixed timer, while preserving the exact
/// deadline, kill/reap cleanup, and output bound.
pub(super) fn bounded_command_output_capped(
    mut command: Command,
    wait: Duration,
    max_bytes: u64,
) -> std::io::Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn_with_required_environment()?;
    let Some(deadline) = tokio::time::Instant::now().checked_add(wait) else {
        kill_and_reap(&mut child);
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "systemctl allowance overflows the clock",
        ));
    };
    let Some(pipe) = child.stdout.take() else {
        kill_and_reap(&mut child);
        return Err(std::io::Error::other("systemctl output missing"));
    };
    let done: Arc<PipeState> = Arc::new((Mutex::new(None), Condvar::new()));
    let done_tx = Arc::clone(&done);
    let reader = match thread::Builder::new()
        .name("systemctl-stdout".to_owned())
        .spawn(move || {
            let mut stdout = Vec::new();
            let read = pipe
                .take(max_bytes.saturating_add(1))
                .read_to_end(&mut stdout)
                .map(|_| stdout);
            if let Ok(mut slot) = done_tx.0.lock() {
                *slot = Some(read);
                done_tx.1.notify_all();
            }
        }) {
        Ok(reader) => reader,
        Err(error) => {
            kill_and_reap(&mut child);
            return Err(error);
        }
    };

    let stdout = match wait_for_pipe(&done, deadline) {
        Ok(Ok(stdout)) => {
            let _ = reader.join();
            stdout
        }
        Ok(Err(error)) | Err(error) => {
            kill_and_reap(&mut child);
            join_reader_bounded(&done, reader);
            return Err(error);
        }
    };

    if stdout.len() as u64 > max_bytes {
        if child.try_wait()?.is_none() {
            kill_and_reap(&mut child);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "systemctl output exceeds bound",
        ));
    }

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

fn wait_for_pipe(
    done: &PipeState,
    deadline: tokio::time::Instant,
) -> std::io::Result<std::io::Result<Vec<u8>>> {
    let mut guard = done
        .0
        .lock()
        .map_err(|_| std::io::Error::other("systemctl reader state poisoned"))?;
    loop {
        if let Some(result) = guard.take() {
            return Ok(result);
        }
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "systemctl allowance exhausted",
            ));
        };
        let (next, _) = done
            .1
            .wait_timeout(guard, remaining)
            .map_err(|_| std::io::Error::other("systemctl reader wait poisoned"))?;
        guard = next;
    }
}

fn finish_child_exit(
    child: &mut Child,
    deadline: tokio::time::Instant,
) -> std::io::Result<ExitStatus> {
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "systemctl allowance exhausted",
            ));
        };
        thread::sleep(pause.min(remaining));
        pause = (pause * 2).min(Duration::from_millis(10));
    }
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn join_reader_bounded(done: &PipeState, reader: thread::JoinHandle<()>) {
    if let Ok(guard) = done.0.lock() {
        if let Ok((guard, _)) =
            done.1
                .wait_timeout_while(guard, Duration::from_millis(50), |slot| slot.is_none())
        {
            if guard.is_some() {
                drop(guard);
                let _ = reader.join();
            }
        }
    }
}
