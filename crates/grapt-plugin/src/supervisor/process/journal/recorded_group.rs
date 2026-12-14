//! The reclaim authority for a crashed supervisor's sentinel group. Only the
//! journal may mint one, and only through it may that group be signalled.

use crate::supervisor::process::signal::{
    bridge_id, Identity, Own, Probe, Refusal, Seen, Sent, Signals, LAUNCHD,
};

/// The authority to signal one recorded sentinel's group after a crash.
/// Its fields are private, and only the journal can build (`decide`, after
/// the record verified) or spend it (`signal`), which re-reads every
/// condition (`holds`) before the one `killpg` it allows, so a target built from facts that no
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
    pub(in crate::supervisor::process::journal) fn verified(
        sentinel: Identity,
        owner_pid: u32,
        owner_started: u64,
    ) -> Self {
        Self {
            group: sentinel.pid,
            sentinel,
            owner_pid,
            owner_started,
        }
    }

    fn group(&self) -> u32 {
        self.group
    }

    pub(in crate::supervisor::process::journal) fn sentinel(&self) -> Identity {
        self.sentinel
    }

    /// Send SIGKILL to the recorded group only if every condition still
    /// holds, behind the same bridge-ID refusals as every other target.
    pub(in crate::supervisor::process::journal) fn signal(
        &self,
        own: Own,
        probe: &impl Probe,
        signals: &mut impl Signals,
    ) -> Result<Sent, Refusal> {
        let id = bridge_id(self.group(), own)?;
        bridge_id(self.sentinel().pid, own)?;
        if !self.holds(probe) {
            return Err(Refusal::Unverified(self.group()));
        }
        signals
            .kill_group(id)
            .map(|()| Sent::Signalled)
            .map_err(|error| Refusal::Failed(self.group(), error))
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
pub(in crate::supervisor::process::journal) fn fits_parent(
    parent: Option<u32>,
    owner: u32,
) -> bool {
    parent == Some(LAUNCHD) || parent == Some(owner)
}
