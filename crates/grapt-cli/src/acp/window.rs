//! Window leases on the Sessions this connection has attached.
//!
//! The service stops a Session's turn a grace period after its last window
//! leaves. Holding one window per attached Session for as long as it stays
//! attached lets the service, not this client, stop a turn whose ACP client is
//! gone, however it went: closed stdin, a broken stdout or a killed process.
//! Another client's window keeps the Session running.
//!
//! A prompt's own event stream claims the same window, so while it runs the
//! idle window is lent to it and closed. An attached Session costs one event
//! stream whether it is idle or prompting: idle windows that fill the
//! service's stream capacity cannot leave an attached Session unpromptable.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use grapt_types::SessionId;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::client_slot::ClientSlot;
use super::peer::Peer;
use super::session_state::RegisteredMcp;

/// The first wait before reopening a window that ended, doubled after each
/// failed reopen up to [`MAX_REOPEN_WAIT`]: well inside the service's grace,
/// without hammering a service that refuses.
const FIRST_REOPEN_WAIT: Duration = Duration::from_millis(250);
const MAX_REOPEN_WAIT: Duration = Duration::from_secs(5);
/// How long a prompt waits for the idle window it borrows to close.
const LEND_WAIT: Duration = Duration::from_secs(2);

/// Where one Session's window stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Lease {
    /// The first attempt has not settled.
    Opening,
    /// The service holds the window.
    Held,
    /// Neither side has confirmed a window yet.
    Lending,
    /// A borrower received server.connected.
    Borrowed,
    /// The window was refused or ended, for this reason; it is being reopened.
    Lost(String),
}

/// One attach's hold on a Session's window, settled by
/// [`Windows::publish`] or [`Windows::release_claim`].
#[derive(Debug)]
pub(super) struct Claim {
    lease: watch::Receiver<Lease>,
    loans: watch::Receiver<Loans>,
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
    loans: watch::Sender<Loans>,
    revoked: watch::Sender<bool>,
}

#[derive(Debug, Default, Clone, Copy)]
struct Loans {
    lent: usize,
    connected: usize,
}

impl Claim {
    // A resume can race the keeper waking up on handback.
    pub(super) async fn settled(&mut self) -> Result<Lease, watch::error::RecvError> {
        let loans = &self.loans;
        self.lease
            .wait_for(|lease| match lease {
                Lease::Opening | Lease::Lending => false,
                Lease::Borrowed => loans.borrow().connected > 0,
                Lease::Held => loans.borrow().lent == 0,
                Lease::Lost(_) => true,
            })
            .await
            .map(|lease| lease.clone())
    }
}

impl Holder {
    fn stop(self) -> JoinHandle<()> {
        self.revoked.send_replace(true);
        self.task.abort();
        self.task
    }

    fn is(&self, generation: u64) -> bool {
        self.generation == generation && !self.task.is_finished()
    }

    fn lease_live(&self) -> bool {
        let loans = *self.loans.borrow();
        match *self.lease.borrow() {
            Lease::Held => loans.lent == 0,
            Lease::Borrowed => loans.connected > 0,
            Lease::Opening | Lease::Lending | Lease::Lost(_) => false,
        }
    }
}

#[derive(Debug, Default)]
struct Holders {
    last: u64,
    by_session: BTreeMap<SessionId, Holder>,
    /// Monotonic claim counter per session so creation rollback can detect
    /// any concurrent attach that arrived during disposal or retry backoff.
    session_epochs: BTreeMap<SessionId, u64>,
}

/// One held window per attached Session; dropping it releases them all.
#[derive(Debug, Default)]
pub(super) struct Windows(Mutex<Holders>);

impl Windows {
    /// Claim a window on `session`. A window this connection already keeps
    /// for it is shared, never replaced, so a second attach cannot drop a
    /// healthy lease.
    pub(super) fn hold(
        &self,
        clients: Arc<ClientSlot>,
        peer: Peer,
        registered: Arc<RegisteredMcp>,
        session: &SessionId,
    ) -> Claim {
        self.hold_with(session, |lease, lent| {
            let session = session.clone();
            tokio::spawn(keep(clients, peer, registered, session, lease, lent))
        })
    }

    fn hold_with(
        &self,
        session: &SessionId,
        start: impl FnOnce(watch::Sender<Lease>, watch::Receiver<Loans>) -> JoinHandle<()>,
    ) -> Claim {
        let mut holders = self.lock();
        let epoch = holders.session_epochs.entry(session.clone()).or_default();
        *epoch = epoch.saturating_add(1);
        if let Some(holder) = holders
            .by_session
            .get_mut(session)
            .filter(|holder| !holder.task.is_finished())
        {
            holder.waiters = holder.waiters.saturating_add(1);
            return Claim {
                lease: holder.lease.clone(),
                loans: holder.loans.subscribe(),
                generation: holder.generation,
            };
        }
        holders.last = holders.last.saturating_add(1);
        let generation = holders.last;
        let (state, lease) = watch::channel(Lease::Opening);
        let (loans, lending) = watch::channel(Loans::default());
        let counts = loans.subscribe();
        let holder = Holder {
            task: start(state, lending),
            lease: lease.clone(),
            generation,
            waiters: 1,
            published: false,
            loans,
            revoked: watch::channel(false).0,
        };
        if let Some(finished) = holders.by_session.insert(session.clone(), holder) {
            finished.stop();
        }
        Claim {
            lease,
            generation,
            loans: counts,
        }
    }

    /// Settle a claim as published only if holder `generation` still holds
    /// a live window on `session`; false if closed or lost meanwhile.
    pub(super) fn publish(&self, session: &SessionId, generation: u64) -> bool {
        let mut holders = self.lock();
        let Some(holder) = holders
            .by_session
            .get_mut(session)
            .filter(|h| h.is(generation) && h.lease_live())
        else {
            return false;
        };
        holder.waiters = holder.waiters.saturating_sub(1);
        holder.published = true;
        true
    }

    /// Settle a claim that will not be published. Its window is released
    /// only once no published Session and no other waiting attach shares it.
    /// Returns the stopped keeper handle and current session epoch when this
    /// claim removed the holder.
    fn release_claim_handle(
        &self,
        session: &SessionId,
        generation: u64,
    ) -> Option<(JoinHandle<()>, u64)> {
        let mut holders = self.lock();
        let holder = holders
            .by_session
            .get_mut(session)
            .filter(|holder| holder.generation == generation)?;
        holder.waiters = holder.waiters.saturating_sub(1);
        if holder.published || holder.waiters > 0 {
            return None;
        }
        let handle = holders.by_session.remove(session).map(Holder::stop)?;
        let epoch = holders.session_epochs.get(session).copied().unwrap_or(0);
        Some((handle, epoch))
    }

    #[cfg(test)]
    pub(super) fn release_claim(&self, session: &SessionId, generation: u64) {
        let _ = self.release_claim_handle(session, generation);
    }

    /// Release an unpublished claim and await keeper disposal if it was the
    /// last holder on `session`. Returns `Some(epoch)` when this call removed
    /// the holder (no other attach on this connection owns `session`), where
    /// `epoch` advances on every subsequent claim for `session`.
    pub(super) async fn release_claim_wait(
        &self,
        session: &SessionId,
        generation: u64,
    ) -> Option<u64> {
        let (handle, epoch) = self.release_claim_handle(session, generation)?;
        let _ = handle.await;
        Some(epoch)
    }

    pub(super) fn session_epoch(&self, session: &SessionId) -> u64 {
        self.lock()
            .session_epochs
            .get(session)
            .copied()
            .unwrap_or(0)
    }

    pub(super) fn has_holder(&self, session: &SessionId) -> bool {
        self.lock().by_session.contains_key(session)
    }

    /// Lend `session`'s window to a prompt whose own event stream claims it,
    /// for as long as the returned guard lives: the idle window closes, and
    /// reopens once the last such prompt ends. Fail closed on timeout.
    pub(super) async fn lend(
        &self,
        session: &SessionId,
    ) -> Result<Option<Lending>, super::RpcFault> {
        let (lending, mut lease) = {
            let holders = self.lock();
            let Some(holder) = holders
                .by_session
                .get(session)
                .filter(|h| !h.task.is_finished())
            else {
                return Ok(None);
            };
            holder.loans.send_modify(|loans| loans.lent += 1);
            (
                Lending {
                    loans: holder.loans.clone(),
                    revoked: holder.revoked.subscribe(),
                    connected: false,
                },
                holder.lease.clone(),
            )
        };
        let closed = lease.wait_for(|lease| matches!(lease, Lease::Lending | Lease::Borrowed));
        tokio::select! {
            biased;
            () = lending.wait_revoked() => Ok(None),
            result = tokio::time::timeout(LEND_WAIT, closed) => match result {
                Ok(Ok(_)) => Ok(Some(lending)),
                Ok(Err(_)) => Ok(None),
                Err(_) => Err(super::RpcFault::internal("idle session window did not yield within 2s")),
            },
        }
    }

    pub(super) fn release(&self, session: &SessionId) {
        if let Some(holder) = self.lock().by_session.remove(session) {
            holder.stop();
        }
    }

    pub(super) fn release_all(&self) {
        for holder in std::mem::take(&mut self.lock().by_session).into_values() {
            holder.stop();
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

/// One prompt's loan of a Session's window; dropping it returns the window.
#[derive(Debug)]
pub(super) struct Lending {
    loans: watch::Sender<Loans>,
    revoked: watch::Receiver<bool>,
    connected: bool,
}

impl Lending {
    pub(super) fn confirm_connected(&mut self) {
        if !self.connected && !self.is_revoked() {
            self.connected = true;
            self.loans.send_modify(|loans| loans.connected += 1);
        }
    }

    pub(super) fn mark_disconnected(&mut self) {
        if std::mem::take(&mut self.connected) {
            self.loans.send_modify(|loans| loans.connected -= 1);
        }
    }

    pub(super) fn is_revoked(&self) -> bool {
        *self.revoked.borrow() || self.revoked.has_changed().is_err()
    }

    pub(super) fn wait_revoked(&self) -> impl std::future::Future<Output = ()> + 'static {
        let mut revoked = self.revoked.clone();
        async move {
            let _ = revoked.wait_for(|closed| *closed).await;
        }
    }
}

impl Drop for Lending {
    fn drop(&mut self) {
        self.mark_disconnected();
        self.loans.send_modify(|loans| loans.lent -= 1);
    }
}

/// Keep `session`'s window open, reading and discarding its events so the
/// service never drops it as a stalled subscriber, and reopen it whenever it
/// ends, publishing each change on `lease`. Each loss and each refused reopen
/// is named once per outage. No idle window is kept while a prompt borrows it.
async fn keep(
    clients: Arc<ClientSlot>,
    peer: Peer,
    registered: Arc<RegisteredMcp>,
    session: SessionId,
    lease: watch::Sender<Lease>,
    mut lent: watch::Receiver<Loans>,
) {
    let mut wait = FIRST_REOPEN_WAIT;
    let mut reported = false;
    loop {
        let loans = *lent.borrow_and_update();
        if loans.lent > 0 {
            lease.send_replace(if loans.connected > 0 {
                Lease::Borrowed
            } else {
                Lease::Lending
            });
            if lent.changed().await.is_err() {
                return;
            }
            continue;
        }
        if matches!(*lease.borrow(), Lease::Borrowed | Lease::Held) {
            lease.send_replace(Lease::Lending);
        }
        let lost = tokio::select! {
            changed = lent.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
            lost = hold_once(&clients, &session, &lease, &mut wait, &mut reported) => lost,
        };
        if !reported {
            reported = true;
            peer.diagnostic(format!("ACP window on session {session} {lost}; retrying"));
        }
        registered.forget(&session).await;
        lease.send_replace(Lease::Lost(lost));
        tokio::select! {
            changed = lent.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = tokio::time::sleep(wait) => wait = (wait * 2).min(MAX_REOPEN_WAIT),
        }
    }
}

/// Open `session`'s window once and read it until it ends; returns why the
/// window was lost.
async fn hold_once(
    clients: &ClientSlot,
    session: &SessionId,
    lease: &watch::Sender<Lease>,
    wait: &mut Duration,
    reported: &mut bool,
) -> String {
    match clients.session_window(session).await {
        Ok(mut stream) => {
            lease.send_replace(Lease::Held);
            let ended = loop {
                if let Err(error) = stream.next().await {
                    break error;
                }
                *wait = FIRST_REOPEN_WAIT;
                *reported = false;
            };
            format!("ended ({ended})")
        }
        Err(error) => format!("could not open ({error})"),
    }
}

#[cfg(test)]
#[path = "window_tests.rs"]
mod tests;
