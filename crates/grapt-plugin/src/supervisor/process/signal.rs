//! The one gate every macOS kill by PID or group ID passes (SC-MAC-02).
//!
//! Without a kernel container, a kill names a number, and a number can be
//! someone else's. So no target is signalled unless it is provably the
//! bridge's: never 0 (the caller's own group), 1 (launchd), an ID that wraps
//! negative, or the supervisor's own process or group. A process is signalled
//! only while its recorded identity (PID plus start time) still matches. A
//! group is signalled only on the authority of an unreaped child of ours that
//! is in that group right now: an unreaped child's PID cannot be reused, and a
//! group ID is never reused while one of its members is unreaped, so the ID
//! is still the bridge's even after the leader was reaped. Anything that
//! cannot be verified is refused and reported, never guessed.
//!
//! A single process outside the group is signalled only if, re-read just
//! before the signal, its start time equals the recorded one and is no
//! earlier than the leader's, and its parent is the recorded parent with that
//! parent's own identity unchanged, or launchd for an escapee it adopted.
//! Residual risk, stated with `ContainmentKind::Watchdog`: start times are
//! whole seconds and macOS has no process handle to signal through, so a
//! process that exits and whose PID is reused, by a child of the same
//! recorded parent, within the same second and between the re-read and the
//! signal, would be signalled.
//!
//! Killing an unreaped `std::process::Child` through its own handle needs no
//! gate: the kernel holds that identity until the reap.

use std::fmt;

/// A recorded process identity: the process, and the parent it was seen under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::supervisor) struct Identity {
    pub(super) pid: u32,
    pub(super) started: u64,
    pub(super) parent: Option<u32>,
    pub(super) parent_started: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// One process, signalled only while its identity still matches and it
    /// started no earlier than `floor`, the bridge leader's start.
    Process { identity: Identity, floor: u64 },
    /// A whole group, authorized by `holder`: an unreaped child of ours whose
    /// current group must be `group`. The caller holds that child unreaped.
    Group { group: u32, holder: u32 },
    /// A crashed supervisor's sentinel group, authorized only by a verified
    /// journal record.
    RecordedGroup(RecordedGroup),
}

/// The authority to signal one recorded sentinel's group after a crash.
/// Its fields are private and it is built only by the journal's `decide`,
/// after the record verified; the gate re-reads every condition (`holds`)
/// before the one `killpg` it allows, so a target built from facts that no
/// longer hold is refused, never signalled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordedGroup {
    group: u32,
    sentinel: Identity,
    owner_pid: u32,
    owner_started: u64,
}

impl RecordedGroup {
    /// The sentinel's group, owned by the recorded supervisor `owner_pid`
    /// that started at `owner_started`. The sentinel leads its group, so the
    /// group ID is the sentinel's PID.
    pub(super) fn verified(sentinel: Identity, owner_pid: u32, owner_started: u64) -> Self {
        Self {
            group: sentinel.pid,
            sentinel,
            owner_pid,
            owner_started,
        }
    }

    pub(super) fn group(&self) -> u32 {
        self.group
    }

    pub(super) fn sentinel(&self) -> Identity {
        self.sentinel
    }

    /// The gate's check, re-read just before the signal: the owner is still
    /// gone (absent, or its PID reused), and the sentinel still leads the
    /// group under its recorded identity and an expected parent.
    fn holds(&self, census: &impl Probe) -> bool {
        let sentinel = self.sentinel;
        let owner_gone = match census.observe(self.owner_pid) {
            Seen::Gone => true,
            Seen::Alive { started, .. } => started != self.owner_started,
            Seen::Unreadable => false,
        };
        owner_gone
            && sentinel.pid == self.group
            && matches!(
                census.observe(sentinel.pid),
                Seen::Alive { started, parent }
                    if started == sentinel.started && fits_parent(parent, self.owner_pid)
            )
            && census.group_of(sentinel.pid) == Some(self.group)
    }
}

/// Whether a recorded sentinel's parent is one it may have: launchd, which
/// adopted it, or the supervisor that recorded it.
pub(super) fn fits_parent(parent: Option<u32>, owner: u32) -> bool {
    parent == Some(LAUNCHD) || parent == Some(owner)
}

/// The supervisor itself, which is never a target.
#[derive(Clone, Copy, Debug)]
pub(super) struct Own {
    pub(super) pid: u32,
    pub(super) group: u32,
}

/// A process as the platform reads it now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Seen {
    Alive {
        started: u64,
        parent: Option<u32>,
    },
    /// No such process: there is nothing to kill.
    Gone,
    /// The process exists but its identity could not be read.
    Unreadable,
}

/// What one kernel lookup by PID answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lookup {
    Found,
    /// ESRCH: the kernel has no live process by that PID.
    Missing,
    /// Any other failure: nothing is known.
    Failed,
}

/// A PID the process table could not describe, judged by two kernel
/// lookups: a null signal, which on Darwin still finds an unreaped zombie,
/// and the group lookup, which does not. Missing from the first, there is no
/// process; found by the first and missing from the second, it is a zombie,
/// dead and unable to run, so there is nothing to kill either. Anything else
/// is unreadable and refused.
pub(super) fn unlisted(null_signal: Lookup, group: Lookup) -> Seen {
    match (null_signal, group) {
        (Lookup::Missing, _) | (Lookup::Found, Lookup::Missing) => Seen::Gone,
        _ => Seen::Unreadable,
    }
}

pub(super) trait Probe {
    fn observe(&self, pid: u32) -> Seen;
    fn group_of(&self, pid: u32) -> Option<u32>;
}

/// launchd adopts every orphan on macOS.
const LAUNCHD: u32 = 1;

/// The kernel's refusal to deliver a kill, carried as the typed errno the
/// kernel reported. Only the macOS backend signals processes directly, so
/// only it produces one; every other platform compiles the type for the
/// trait and never constructs it.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct KillFailure(nix::errno::Errno);

#[cfg(not(target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct KillFailure(i32);

#[cfg(target_os = "macos")]
impl KillFailure {
    /// The errno a platform kill returned.
    pub(super) fn new(errno: nix::errno::Errno) -> Self {
        Self(errno)
    }
}

impl fmt::Display for KillFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(target_os = "macos")]
        {
            // The errno's own platform text, exactly as the kernel reported it.
            self.0.fmt(formatter)
        }
        #[cfg(not(target_os = "macos"))]
        {
            write!(formatter, "errno {}", self.0)
        }
    }
}

#[cfg(target_os = "macos")]
impl std::error::Error for KillFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // The kernel's errno is the cause, so a `Refusal::Failed` walk
        // reaches the typed errno instead of a raw integer.
        Some(&self.0)
    }
}

#[cfg(not(target_os = "macos"))]
impl std::error::Error for KillFailure {}

/// The kills themselves. Production maps "no such process" to `Ok`.
pub(super) trait Signals {
    fn kill(&mut self, pid: i32) -> Result<(), KillFailure>;
    fn kill_group(&mut self, group: i32) -> Result<(), KillFailure>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sent {
    Signalled,
    /// The process had already exited.
    Gone,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// 0, 1 or a wrapping ID: no bridge process can hold it.
    NotABridgeId(u32),
    /// The supervisor's own process or group.
    Own(u32),
    /// The PID now belongs to a different process: not the bridge's.
    Reused(u32),
    /// The process started before the bridge leader did.
    BeforeLeader(u32),
    /// The process's parent, or that parent's identity, is not the recorded one.
    ParentChanged(u32),
    /// The target could not be verified as the bridge's.
    Unverified(u32),
    /// The kill itself failed.
    Failed(u32, KillFailure),
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotABridgeId(id) => write!(formatter, "{id} is not a bridge process ID"),
            Self::Own(id) => write!(formatter, "{id} is the supervisor's own process or group"),
            Self::Reused(pid) => write!(formatter, "PID {pid} now belongs to another process"),
            Self::BeforeLeader(pid) => {
                write!(formatter, "PID {pid} started before the bridge leader")
            }
            Self::ParentChanged(pid) => {
                write!(
                    formatter,
                    "PID {pid} is no longer under its recorded parent"
                )
            }
            Self::Unverified(id) => write!(formatter, "{id} could not be verified as the bridge's"),
            Self::Failed(id, error) => write!(formatter, "{id} could not be killed: {error}"),
        }
    }
}

impl std::error::Error for Refusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotABridgeId(_)
            | Self::Own(_)
            | Self::Reused(_)
            | Self::BeforeLeader(_)
            | Self::ParentChanged(_)
            | Self::Unverified(_) => None,
            Self::Failed(_, error) => Some(error),
        }
    }
}

/// The checked form of an ID a bridge process or group can hold.
pub(super) fn bridge_id(raw: u32, own: Own) -> Result<i32, Refusal> {
    let id = i32::try_from(raw)
        .ok()
        .filter(|id| *id > 1)
        .ok_or(Refusal::NotABridgeId(raw))?;
    if raw == own.pid || raw == own.group {
        return Err(Refusal::Own(raw));
    }
    Ok(id)
}

/// Send SIGKILL to `target` only if it is provably the bridge's.
pub(super) fn signal(
    target: Target,
    own: Own,
    probe: &impl Probe,
    signals: &mut impl Signals,
) -> Result<Sent, Refusal> {
    match target {
        Target::Process { identity, floor } => {
            let pid = bridge_id(identity.pid, own)?;
            // Re-read now: the identity a sample recorded may be stale.
            let (started, parent) = match probe.observe(identity.pid) {
                Seen::Gone => return Ok(Sent::Gone),
                Seen::Unreadable => return Err(Refusal::Unverified(identity.pid)),
                Seen::Alive { started, parent } => (started, parent),
            };
            if started != identity.started {
                return Err(Refusal::Reused(identity.pid));
            }
            if started < floor {
                return Err(Refusal::BeforeLeader(identity.pid));
            }
            if parent != Some(LAUNCHD) && !parent_holds(identity, parent, probe) {
                return Err(Refusal::ParentChanged(identity.pid));
            }
            signals
                .kill(pid)
                .map(|()| Sent::Signalled)
                .map_err(|error| Refusal::Failed(identity.pid, error))
        }
        Target::RecordedGroup(target) => {
            let id = bridge_id(target.group(), own)?;
            bridge_id(target.sentinel().pid, own)?;
            if !target.holds(probe) {
                return Err(Refusal::Unverified(target.group()));
            }
            signals
                .kill_group(id)
                .map(|()| Sent::Signalled)
                .map_err(|error| Refusal::Failed(target.group(), error))
        }
        Target::Group { group, holder } => {
            let id = bridge_id(group, own)?;
            bridge_id(holder, own)?;
            if probe.group_of(holder) != Some(group) {
                return Err(Refusal::Unverified(group));
            }
            signals
                .kill_group(id)
                .map(|()| Sent::Signalled)
                .map_err(|error| Refusal::Failed(group, error))
        }
    }
}

/// `signal`, re-reading a process that cannot be read until `deadline`.
/// Darwin cannot describe a killed process that is still unreaped (a
/// zombie), though a null signal finds it, so right after a group kill its
/// members read as unreadable until their parent or launchd reaps them; then
/// they read as gone. One still unreadable at the deadline is refused as
/// before. A group's refusal is never retried.
pub(super) fn signal_settled(
    target: Target,
    own: Own,
    probe: &impl Probe,
    signals: &mut impl Signals,
    deadline: tokio::time::Instant,
) -> Result<Sent, Refusal> {
    loop {
        let outcome = signal(target, own, probe, signals);
        let retry = match &outcome {
            Err(Refusal::Unverified(_))
                if matches!(target, Target::Process { .. })
                    && tokio::time::Instant::now() < deadline =>
            {
                true
            }
            // Every outcome is listed so a new `Refusal` variant fails
            // here with E0004 until its retry policy is decided.
            Ok(Sent::Signalled | Sent::Gone)
            | Err(
                Refusal::NotABridgeId(_)
                | Refusal::Own(_)
                | Refusal::Reused(_)
                | Refusal::BeforeLeader(_)
                | Refusal::ParentChanged(_)
                | Refusal::Unverified(_)
                | Refusal::Failed(..),
            ) => false,
        };
        if retry {
            std::thread::sleep(std::time::Duration::from_millis(10));
            continue;
        }
        return outcome;
    }
}

/// Whether `parent` is the recorded parent and that parent is still the
/// process it was when recorded.
fn parent_holds(identity: Identity, parent: Option<u32>, probe: &impl Probe) -> bool {
    let (Some(recorded), Some(recorded_started)) = (identity.parent, identity.parent_started)
    else {
        return false;
    };
    parent == Some(recorded)
        && matches!(
            probe.observe(recorded),
            Seen::Alive { started, .. } if started == recorded_started
        )
}

#[cfg(test)]
#[path = "signal_tests.rs"]
mod tests;
