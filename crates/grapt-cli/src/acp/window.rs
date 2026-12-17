//! Window leases on the Sessions this connection has attached.
//!
//! The service stops a Session's turn a grace period after its last window
//! leaves. Holding one window per attached Session for as long as it stays
//! attached lets the service, not this client, stop a turn whose ACP client is
//! gone, however it went: closed stdin, a broken stdout or a killed process.
//! Another client's window keeps the Session running.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use grapt_types::SessionId;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::client_slot::ClientSlot;
use super::peer::Peer;

/// The first wait before reopening a window that ended, doubled after each
/// failed reopen up to [`MAX_REOPEN_WAIT`]: well inside the service's grace,
/// without hammering a service that refuses.
const FIRST_REOPEN_WAIT: Duration = Duration::from_millis(250);
const MAX_REOPEN_WAIT: Duration = Duration::from_secs(5);

/// Where one Session's window stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Lease {
    /// The first attempt has not settled.
    Opening,
    /// The service holds the window.
    Held,
    /// The window was refused or ended, for this reason; it is being reopened.
    Lost(String),
}

/// One attach's hold on a Session's window, settled by
/// [`Windows::publish`] or [`Windows::release_claim`].
#[derive(Debug)]
pub(super) struct Claim {
    pub(super) lease: watch::Receiver<Lease>,
    /// Which holder keeps the window; every new holder gets a larger one.
    pub(super) generation: u64,
}

#[derive(Debug)]
struct Holder {
    task: JoinHandle<()>,
    lease: watch::Receiver<Lease>,
    generation: u64,
    /// Attaches holding a claim they have not yet published or released.
    waiters: usize,
    /// Whether an attach made the Session promptable on this window.
    published: bool,
}

impl Holder {
    fn is(&self, generation: u64) -> bool {
        self.generation == generation && !self.task.is_finished()
    }
}

#[derive(Debug, Default)]
struct Holders {
    last: u64,
    by_session: BTreeMap<SessionId, Holder>,
}

/// One held window per attached Session; dropping it releases them all.
#[derive(Debug, Default)]
pub(super) struct Windows(Mutex<Holders>);

impl Windows {
    /// Claim a window on `session`. A window this connection already keeps
    /// for it is shared, never replaced, so a second attach cannot drop a
    /// healthy lease.
    pub(super) fn hold(&self, clients: Arc<ClientSlot>, peer: Peer, session: &SessionId) -> Claim {
        self.hold_with(session, |lease| {
            tokio::spawn(keep(clients, peer, session.clone(), lease))
        })
    }

    fn hold_with(
        &self,
        session: &SessionId,
        start: impl FnOnce(watch::Sender<Lease>) -> JoinHandle<()>,
    ) -> Claim {
        let mut holders = self.lock();
        if let Some(holder) = holders
            .by_session
            .get_mut(session)
            .filter(|holder| !holder.task.is_finished())
        {
            holder.waiters = holder.waiters.saturating_add(1);
            return Claim {
                lease: holder.lease.clone(),
                generation: holder.generation,
            };
        }
        holders.last = holders.last.saturating_add(1);
        let generation = holders.last;
        let (state, lease) = watch::channel(Lease::Opening);
        let holder = Holder {
            task: start(state),
            lease: lease.clone(),
            generation,
            waiters: 1,
            published: false,
        };
        if let Some(finished) = holders.by_session.insert(session.clone(), holder) {
            finished.task.abort();
        }
        Claim { lease, generation }
    }

    /// Settle a claim as published, if holder `generation` still keeps
    /// `session`'s window; false when the window was released meanwhile.
    pub(super) fn publish(&self, session: &SessionId, generation: u64) -> bool {
        let mut holders = self.lock();
        let Some(holder) = holders
            .by_session
            .get_mut(session)
            .filter(|h| h.is(generation))
        else {
            return false;
        };
        holder.waiters = holder.waiters.saturating_sub(1);
        holder.published = true;
        true
    }

    /// Settle a claim that will not be published. Its window is released
    /// only once no published Session and no other waiting attach shares it.
    pub(super) fn release_claim(&self, session: &SessionId, generation: u64) {
        let mut holders = self.lock();
        let Some(holder) = holders
            .by_session
            .get_mut(session)
            .filter(|holder| holder.generation == generation)
        else {
            return;
        };
        holder.waiters = holder.waiters.saturating_sub(1);
        if holder.published || holder.waiters > 0 {
            return;
        }
        if let Some(holder) = holders.by_session.remove(session) {
            holder.task.abort();
        }
    }

    pub(super) fn release(&self, session: &SessionId) {
        if let Some(holder) = self.lock().by_session.remove(session) {
            holder.task.abort();
        }
    }

    pub(super) fn release_all(&self) {
        for holder in std::mem::take(&mut self.lock().by_session).into_values() {
            holder.task.abort();
        }
    }

    fn lock(&self) -> MutexGuard<'_, Holders> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// Keep `session`'s window open, reading and discarding its events so the
/// service never drops it as a stalled subscriber, and reopen it whenever it
/// ends, publishing each change on `lease`. Each loss and each refused reopen
/// is named once per outage.
async fn keep(
    clients: Arc<ClientSlot>,
    peer: Peer,
    session: SessionId,
    lease: watch::Sender<Lease>,
) {
    let mut wait = FIRST_REOPEN_WAIT;
    let mut reported = false;
    loop {
        let lost = match clients.session_window(&session).await {
            Ok(mut stream) => {
                lease.send_replace(Lease::Held);
                let ended = loop {
                    if let Err(error) = stream.next().await {
                        break error;
                    }
                    wait = FIRST_REOPEN_WAIT;
                    reported = false;
                };
                format!("ended ({ended})")
            }
            Err(error) => format!("could not open ({error})"),
        };
        if !reported {
            reported = true;
            peer.diagnostic(format!("ACP window on session {session} {lost}; retrying"));
        }
        lease.send_replace(Lease::Lost(lost));
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(MAX_REOPEN_WAIT);
    }
}

#[cfg(test)]
#[path = "window_tests.rs"]
mod tests;
