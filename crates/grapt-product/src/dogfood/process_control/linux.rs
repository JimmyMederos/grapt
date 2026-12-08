//! Linux cleanup while the unreaped leader reserves its group and own session.
use rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::sync::{Arc, Mutex};
use tokio::sync::{oneshot, Semaphore, SemaphorePermit, TryAcquireError};
use tokio::time::Instant;

use super::control::lock;

const MAX_CENSUS_ENTRIES: usize = 65_536;
const MAX_STAT_BYTES: u64 = 8192;
static CENSUS_SLOTS: Semaphore = Semaphore::const_new(4);

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum LinuxCensusError {
    #[error("terminal process-group census capacity deadline exceeded")]
    CapacityDeadline(#[source] tokio::time::error::Elapsed),
    #[error("terminal process-group census capacity is unavailable")]
    CapacityUnavailable(#[source] tokio::sync::AcquireError),
    #[error("terminal process-group census capacity is unavailable")]
    CapacityClosed(#[source] TryAcquireError),
    #[error("terminal process-group cleanup exceeded its observation deadline")]
    ObservationTimeout(#[source] tokio::time::error::Elapsed),
    #[error("terminal process-group census worker did not return a result")]
    WorkerLost(#[source] oneshot::error::RecvError),
    #[error("terminal process-group census worker did not return a result")]
    WorkerClosed(#[source] oneshot::error::TryRecvError),
    #[error("terminal process group exceeds platform identity bounds")]
    GroupBounds(#[source] std::num::TryFromIntError),
    #[error("terminal group observation requires a private positive group")]
    NonPrivateGroup,
    #[error("terminal process-group census omitted the reserved leader")]
    MissingLeader,
    #[error("terminal process-group leader no longer owns its reserved group")]
    LeaderGroupChanged,
    #[error("terminal process-group census unavailable: {0}")]
    CensusUnavailable(#[source] std::io::Error),
    #[error("terminal process-group census exceeds 65536 entries")]
    TooManyEntries,
    #[error("terminal process-group census entry failed: {0}")]
    Entry(#[source] std::io::Error),
    #[error("terminal process-group reserved leader identity changed")]
    LeaderIdentityChanged,
    #[error("terminal process-group cleanup exceeded its observation deadline")]
    ObservationDeadline,
    #[error("terminal session member has an invalid PID")]
    InvalidMemberPid,
    #[error("terminal session member PID {pid} could not be pinned for cleanup: {source}")]
    PinMember {
        pid: i32,
        #[source]
        source: rustix::io::Errno,
    },
    #[error("terminal process-group census signal permission was revoked")]
    SignalRevoked,
    #[error("terminal session member PID {pid} termination failed: {source}")]
    SignalMember {
        pid: i32,
        #[source]
        source: rustix::io::Errno,
    },
    #[error("terminal process-group stat for PID {pid} could not be read: {source}")]
    ReadStat {
        pid: i32,
        #[source]
        source: std::io::Error,
    },
    #[error("terminal process-group stat exceeds 8192 bytes")]
    StatTooLarge,
    #[error("terminal process-group stat identity does not match its entry")]
    StatIdentityMismatch,
    #[error("terminal process-group stat contains an invalid identity")]
    StatInvalidIdentity,
    #[error("terminal process-group stat contains an invalid identity")]
    StatIdentityEncoding(#[source] std::str::Utf8Error),
    #[error("terminal process-group stat contains an invalid identity")]
    StatIdentityNumber(#[source] std::num::ParseIntError),
    #[error("terminal process-group stat has no command delimiter")]
    StatMissingCommand,
    #[error("terminal process-group stat has no closing command delimiter")]
    StatUnclosedCommand,
    #[error("terminal process-group stat has malformed command delimiters")]
    StatMalformedCommand,
    #[error("terminal process-group stat has an invalid task state")]
    StatInvalidState,
    #[error("terminal process-group stat has no parent")]
    StatMissingParent,
    #[error("terminal process-group stat has no group")]
    StatMissingGroup,
    #[error("terminal process-group stat has no session")]
    StatMissingSession,
    #[error("terminal process-group stat has no thread count")]
    StatMissingThreads,
    #[error("terminal process-group stat has an invalid thread count")]
    StatInvalidThreads,
}

pub(in crate::dogfood) struct Observation {
    result: oneshot::Receiver<Result<bool, LinuxCensusError>>,
    signals: Arc<Mutex<bool>>,
}

impl Observation {
    pub(in crate::dogfood) fn poll(
        &mut self,
        deadline: Instant,
    ) -> Result<Option<bool>, LinuxCensusError> {
        match self.result.try_recv() {
            Ok(result) => result.map(Some),
            Err(oneshot::error::TryRecvError::Empty) => {
                check_deadline(deadline)?;
                Ok(None)
            }
            Err(error @ oneshot::error::TryRecvError::Closed) => {
                Err(LinuxCensusError::WorkerClosed(error))
            }
        }
    }
}

impl Drop for Observation {
    fn drop(&mut self) {
        // Fence the short pidfd signal operation, never procfs I/O. Even a
        // queued or blocked worker cannot signal after its owner may reap.
        *lock(&self.signals) = false;
    }
}

/// Observe the original group and, when the leader owns its session, terminate
/// job-control groups in that session too. Never include a shared host session.
/// The caller keeps the leader unreaped until the observation completes or is
/// dropped; dropping it revokes the worker's signal permission before reaping.
pub(in crate::dogfood) async fn group_running(
    group: u32,
    deadline: Instant,
) -> Result<bool, LinuxCensusError> {
    let permit = tokio::time::timeout_at(deadline, CENSUS_SLOTS.acquire())
        .await
        .map_err(LinuxCensusError::CapacityDeadline)?
        .map_err(LinuxCensusError::CapacityUnavailable)?;
    let mut observation = launch(group, deadline, permit);
    tokio::time::timeout_at(deadline, &mut observation.result)
        .await
        .map_err(LinuxCensusError::ObservationTimeout)?
        .map_err(LinuxCensusError::WorkerLost)?
}

/// The synchronous terminal control only polls a bounded result channel. It
/// neither scans procfs under its mutex nor queues blocking tasks without a slot.
pub(in crate::dogfood) fn start(
    group: u32,
    deadline: Instant,
) -> Result<Option<Observation>, LinuxCensusError> {
    check_deadline(deadline)?;
    match CENSUS_SLOTS.try_acquire() {
        Ok(permit) => Ok(Some(launch(group, deadline, permit))),
        Err(TryAcquireError::NoPermits) => Ok(None),
        Err(error @ TryAcquireError::Closed) => Err(LinuxCensusError::CapacityClosed(error)),
    }
}

fn launch(group: u32, deadline: Instant, permit: SemaphorePermit<'static>) -> Observation {
    let (sender, receiver) = oneshot::channel();
    let signals = Arc::new(Mutex::new(true));
    let worker_signals = Arc::clone(&signals);
    let _worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let result = census(group, deadline, &worker_signals);
        // No observation or signal occurs after publishing the result, so the
        // owner can safely reap its reserved leader once it receives success.
        let _sent = sender.send(result);
    });
    Observation {
        result: receiver,
        signals,
    }
}

fn census(group: u32, deadline: Instant, signals: &Mutex<bool>) -> Result<bool, LinuxCensusError> {
    check_deadline(deadline)?;
    let group = i32::try_from(group).map_err(LinuxCensusError::GroupBounds)?;
    if group <= 1 {
        return Err(LinuxCensusError::NonPrivateGroup);
    }
    let leader_path = std::path::PathBuf::from(format!("/proc/{group}/stat"));
    let reserved = record(&leader_path, group)?.ok_or(LinuxCensusError::MissingLeader)?;
    if reserved.group != group {
        return Err(LinuxCensusError::LeaderGroupChanged);
    }
    let owns_session = reserved.session == group;
    let directory = std::fs::read_dir("/proc").map_err(LinuxCensusError::CensusUnavailable)?;
    let mut leader = false;
    let mut running = false;
    for (index, entry) in directory.enumerate() {
        check_deadline(deadline)?;
        if index >= MAX_CENSUS_ENTRIES {
            return Err(LinuxCensusError::TooManyEntries);
        }
        let entry = entry.map_err(LinuxCensusError::Entry)?;
        let name = entry.file_name();
        let name = name.as_bytes();
        if name.is_empty() || !name.iter().all(u8::is_ascii_digit) {
            continue;
        }
        let pid = number(name)?;
        let path = entry.path().join("stat");
        let Some(task) = record(&path, pid)? else {
            continue;
        };
        if pid == group {
            if task.group != group || task.session != reserved.session {
                return Err(LinuxCensusError::LeaderIdentityChanged);
            }
            leader = true;
        }
        if (task.group == group || (owns_session && task.session == group)) && task.running() {
            running = true;
            if owns_session && task.group != group {
                terminate_session_member(&path, pid, group, deadline, signals)?;
            }
        }
    }
    if !leader {
        return Err(LinuxCensusError::MissingLeader);
    }
    check_deadline(deadline)?;
    Ok(running)
}

fn check_deadline(deadline: Instant) -> Result<(), LinuxCensusError> {
    if Instant::now() >= deadline {
        return Err(LinuxCensusError::ObservationDeadline);
    }
    Ok(())
}

fn terminate_session_member(
    path: &std::path::Path,
    pid: i32,
    session: i32,
    deadline: Instant,
    signals: &Mutex<bool>,
) -> Result<(), LinuxCensusError> {
    check_deadline(deadline)?;
    let identity = Pid::from_raw(pid).ok_or(LinuxCensusError::InvalidMemberPid)?;
    let handle = match pidfd_open(identity, PidfdFlags::empty()) {
        Ok(handle) => handle,
        Err(rustix::io::Errno::SRCH) => return Ok(()),
        Err(error) => {
            return Err(LinuxCensusError::PinMember { pid, source: error });
        }
    };
    // Open the pidfd BEFORE checking membership again. If the numeric PID is
    // reused during this read, the handle can only signal the old, dead task.
    // Never signal a scanned PGID: its leader need not be ours to reap/reserve.
    let Some(task) = record(path, pid)? else {
        return Ok(());
    };
    if task.session == session && task.running() {
        let enabled = lock(signals);
        if !*enabled {
            return Err(LinuxCensusError::SignalRevoked);
        }
        check_deadline(deadline)?;
        match pidfd_send_signal(&handle, Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => (),
            Err(error) => {
                return Err(LinuxCensusError::SignalMember { pid, source: error });
            }
        }
    }
    Ok(())
}

fn record(path: &std::path::Path, pid: i32) -> Result<Option<Task>, LinuxCensusError> {
    let bytes = match stat(path) {
        Ok(bytes) => bytes,
        // Other processes may disappear during a census. The reserved
        // leader cannot: absence is rejected by the final leader check.
        Err(error)
            if error.kind() == ErrorKind::NotFound
                || error.raw_os_error() == Some(nix::errno::Errno::ESRCH as i32) =>
        {
            return Ok(None);
        }
        Err(error) => {
            return Err(LinuxCensusError::ReadStat { pid, source: error });
        }
    };
    if bytes.len() as u64 > MAX_STAT_BYTES {
        return Err(LinuxCensusError::StatTooLarge);
    }
    let task = parse(&bytes)?;
    if task.pid != pid {
        return Err(LinuxCensusError::StatIdentityMismatch);
    }
    Ok(Some(task))
}

fn stat(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_STAT_BYTES + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn number(bytes: &[u8]) -> Result<i32, LinuxCensusError> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return Err(LinuxCensusError::StatInvalidIdentity);
    }
    std::str::from_utf8(bytes)
        .map_err(LinuxCensusError::StatIdentityEncoding)?
        .parse()
        .map_err(LinuxCensusError::StatIdentityNumber)
}

struct Task {
    pid: i32,
    group: i32,
    session: i32,
    state: u8,
    threads: i32,
}

impl Task {
    fn running(&self) -> bool {
        // A zombie main thread alone does not prove that the rest of
        // its thread group stopped. Stopped tasks can also resume.
        !matches!(self.state, b'Z' | b'X' | b'x') || self.threads != 1
    }
}

fn parse(bytes: &[u8]) -> Result<Task, LinuxCensusError> {
    // comm can contain spaces, parentheses and non-UTF-8 bytes. The last ')'
    // ends it; state, parent PID, process group and session follow.
    let start = bytes
        .iter()
        .position(|byte| *byte == b'(')
        .ok_or(LinuxCensusError::StatMissingCommand)?;
    let end = bytes
        .iter()
        .rposition(|byte| *byte == b')')
        .filter(|end| *end > start)
        .ok_or(LinuxCensusError::StatUnclosedCommand)?;
    if start == 0 || bytes.get(start - 1) != Some(&b' ') || bytes.get(end + 1) != Some(&b' ') {
        return Err(LinuxCensusError::StatMalformedCommand);
    }
    let pid = number(bytes[..start].trim_ascii())?;
    let mut fields = bytes[end + 1..]
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let state = fields
        .next()
        .and_then(|state| match state {
            [state] => Some(*state),
            _ => None,
        })
        .filter(|state| b"RSDZTtXxKWPI".contains(state))
        .ok_or(LinuxCensusError::StatInvalidState)?;
    let _parent = number(fields.next().ok_or(LinuxCensusError::StatMissingParent)?)?;
    let group = number(fields.next().ok_or(LinuxCensusError::StatMissingGroup)?)?;
    let session = number(fields.next().ok_or(LinuxCensusError::StatMissingSession)?)?;
    // num_threads is field 20; the next unconsumed field is tty_nr (7).
    let threads = number(fields.nth(13).ok_or(LinuxCensusError::StatMissingThreads)?)?;
    if threads == 0 {
        return Err(LinuxCensusError::StatInvalidThreads);
    }
    Ok(Task {
        pid,
        group,
        session,
        state,
        threads,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn proc_stat_read_error_keeps_the_io_cause_and_display() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let legacy = stat(directory.path())
            .err()
            .ok_or_else(|| std::io::Error::other("directory read unexpectedly succeeded"))?;
        let Err(error) = record(directory.path(), 42) else {
            panic!("directory accepted as a process stat file");
        };
        assert!(matches!(error, LinuxCensusError::ReadStat { pid: 42, .. }));
        let source = error
            .source()
            .and_then(|cause| cause.downcast_ref::<std::io::Error>());
        assert_eq!(
            source.and_then(std::io::Error::raw_os_error),
            legacy.raw_os_error()
        );
        assert_eq!(
            error.to_string(),
            format!("terminal process-group stat for PID 42 could not be read: {legacy}")
        );
        Ok(())
    }
}
