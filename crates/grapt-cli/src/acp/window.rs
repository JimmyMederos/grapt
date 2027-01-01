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
//!
//! The service may wake an idle Session for a background result, so the idle
//! window's events are read by a [`Follow`]er, which shows such a turn to the
//! client. While one runs, a prompt that borrows the window is handed its open
//! stream as well: the turn's approver never leaves it, and none of its events
//! are lost. A prompt hands its own stream back the same way.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use grapt_types::SessionId;
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::client_slot::ClientSlot;
use super::peer::Peer;
use super::session_state::RegisteredMcp;
use crate::client::AdvisoryStream;
use crate::AdvisoryEvent;

/// The first wait before reopening a window that ended, doubled after each
/// failed reopen up to [`MAX_REOPEN_WAIT`]: well inside the service's grace,
/// without hammering a service that refuses.
const FIRST_REOPEN_WAIT: Duration = Duration::from_millis(250);
const MAX_REOPEN_WAIT: Duration = Duration::from_secs(5);
/// How long a prompt waits for the idle window it borrows to close.
const LEND_WAIT: Duration = Duration::from_secs(2);

/// How long a borrowed window finishes the event it is showing; what it cuts
/// off then is recovered from history. Well inside [`LEND_WAIT`].
const YIELD_WAIT: Duration = Duration::from_secs(1);

/// When durable truth that is still owed is looked for again: at once after a
/// failure it would fail the same way.
#[derive(Debug)]
pub(super) struct Again {
    wait: Duration,
    at: Option<Instant>,
}

impl Default for Again {
    fn default() -> Self {
        Self {
            wait: FIRST_REOPEN_WAIT,
            at: None,
        }
    }
}

impl Again {
    /// Resolves once the next look is due, and never while nothing is owed.
    /// Dropped before that, it goes on from where it was when next called.
    pub(super) async fn due(&mut self, owes: bool) {
        if !owes {
            *self = Self::default();
            return std::future::pending().await;
        }
        let wait = self.wait;
        tokio::time::sleep_until(*self.at.get_or_insert_with(|| Instant::now() + wait)).await;
        self.at = None;
        self.wait = (wait * 2).min(MAX_REOPEN_WAIT);
    }
}

pub(super) type Seen<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// Shows the client the turns a Session was woken for, from the events of
/// whichever stream holds its window.
pub(super) trait Follow: Send + Sync {
    fn see<'a>(&'a mut self, event: &'a AdvisoryEvent) -> Seen<'a>;
    /// Background work `event` shows to have ended, which any stream that
    /// holds the window tells of. [`Self::see`] does as much itself.
    fn work<'a>(&'a mut self, event: &'a AdvisoryEvent) -> Seen<'a>;
    /// Events were lost that only matter to background work: ask how that
    /// stands. No woken turn is looked for.
    fn recount(&mut self) -> Seen<'_>;
    /// Whether a woken turn is running or may be about to, as far as the
    /// events seen tell: none that follow may be missed.
    fn following(&self) -> bool;
    /// Events were lost: durable truth is read before the next one is shown.
    fn missed(&mut self);
    /// A window with nothing to follow closed. What runs until the next one
    /// opens is looked for only once something shows that a turn did.
    fn window_closed(&mut self);
    /// Read the durable truth still owed for events that were missed, if any.
    /// An `idle` window, with no prompt about to run, looks for all of them.
    fn reconcile(&mut self, idle: bool) -> Seen<'_>;
    /// Whether that truth is still owed, or something the client is to be told.
    fn owes(&self) -> bool;
    /// This client's prompt `input` takes the run: show what the turns before
    /// it are still owed and leave them. `rows` is history's newest page.
    fn settle<'a>(&'a mut self, input: &'a str, rows: &'a [Value]) -> Seen<'a>;
    /// This client's own prompt `input` ended, so what the Session runs next
    /// without another prompt goes on from it.
    fn prompted(&mut self, input: &str);
}

/// Makes the follower of one Session's window.
pub(super) type Followers = Arc<dyn Fn(&SessionId) -> Box<dyn Follow> + Send + Sync>;

/// What a window's holders hand each other: who follows its woken turns, and
/// the open stream while its events must not be missed.
#[derive(Default)]
struct Carry {
    stream: Option<AdvisoryStream>,
    follower: Option<Box<dyn Follow>>,
}

/// Where a [`Carry`] waits between holders. Closed for good with its holder,
/// so a stream handed over late cannot outlive the window it holds.
struct Baton(watch::Sender<(bool, Carry)>);

impl Default for Baton {
    fn default() -> Self {
        Self(watch::Sender::new((false, Carry::default())))
    }
}

impl Baton {
    /// A holder that was handed no follower leaves whatever waits here.
    fn put(&self, carry: Carry) {
        self.0.send_modify(|(closed, waiting)| {
            if !*closed && carry.follower.is_some() {
                *waiting = carry;
            }
        });
    }

    fn take(&self) -> Carry {
        let mut taken = Carry::default();
        self.0
            .send_modify(|(_, waiting)| std::mem::swap(waiting, &mut taken));
        taken
    }

    fn close(&self) {
        self.0.send_replace((true, Carry::default()));
    }
}

impl std::fmt::Debug for Baton {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Baton").finish_non_exhaustive()
    }
}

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

#[derive(Debug, Default, Clone)]
struct Loans {
    lent: usize,
    connected: usize,
    baton: Arc<Baton>,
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
        self.loans.borrow().baton.close();
        self.task.abort();
        self.task
    }

    fn is(&self, generation: u64) -> bool {
        self.generation == generation && !self.task.is_finished()
    }

    fn lease_live(&self) -> bool {
        let loans = self.loans.borrow();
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
#[derive(Default)]
pub(super) struct Windows {
    holders: Mutex<Holders>,
    followers: OnceLock<Followers>,
}

impl std::fmt::Debug for Windows {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Windows")
            .field("holders", &self.holders)
            .finish_non_exhaustive()
    }
}

impl Windows {
    /// Show what idle windows read through `followers`. Without one, idle
    /// windows discard their events.
    pub(super) fn follow_with(&self, followers: Followers) {
        let _first = self.followers.set(followers);
    }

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
            let keeper = Keeper {
                clients,
                peer,
                registered,
                session: session.clone(),
                lease,
                lent,
                carry: Carry {
                    stream: None,
                    follower: self.followers.get().map(|follower| follower(session)),
                },
            };
            tokio::spawn(keeper.keep())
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
        let (mut lending, mut lease) = {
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
                    carry: Carry::default(),
                },
                holder.lease.clone(),
            )
        };
        let closed = lease.wait_for(|lease| matches!(lease, Lease::Lending | Lease::Borrowed));
        tokio::select! {
            biased;
            () = lending.wait_revoked() => Ok(None),
            result = tokio::time::timeout(LEND_WAIT, closed) => match result {
                Ok(Ok(_)) => {
                    lending.receive();
                    Ok(Some(lending))
                }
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
        self.holders.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// One prompt's loan of a Session's window; dropping it returns the window.
pub(super) struct Lending {
    loans: watch::Sender<Loans>,
    revoked: watch::Receiver<bool>,
    connected: bool,
    carry: Carry,
}

impl Lending {
    /// Take what the idle window left: its stream only while a woken turn
    /// needs it, so any other prompt still runs on one stream.
    fn receive(&mut self) {
        self.carry = self.loans.borrow().baton.take();
        if let Some(follower) = &mut self.carry.follower {
            if self.carry.stream.is_none() || !follower.following() {
                self.carry.stream = None;
                follower.window_closed();
            }
        }
    }

    /// Who follows the Session's woken turns, once the idle window has let go
    /// of them: one still opening may be a moment behind the loan.
    pub(super) fn follower(&mut self) -> Option<&mut (dyn Follow + 'static)> {
        if self.carry.follower.is_none() {
            self.receive();
        }
        self.carry.follower.as_deref_mut()
    }

    /// [`Follow::see`] while the prompt's stream holds the window.
    pub(super) async fn see(&mut self, event: &AdvisoryEvent) {
        if let Some(follower) = self.follower() {
            follower.see(event).await;
        }
    }

    /// [`Follow::work`] while the prompt's stream holds the window.
    pub(super) async fn work(&mut self, event: &AdvisoryEvent) {
        if let Some(follower) = self.follower() {
            follower.work(event).await;
        }
    }

    /// [`Follow::recount`] while the prompt's stream holds the window.
    pub(super) async fn recount(&mut self) {
        if let Some(follower) = self.follower() {
            follower.recount().await;
        }
    }

    /// [`Follow::missed`] while the prompt's stream holds the window.
    pub(super) fn missed(&mut self) {
        if let Some(follower) = self.follower() {
            follower.missed();
        }
    }

    /// [`Follow::reconcile`] while the prompt's stream holds the window.
    pub(super) async fn reconcile(&mut self) {
        if let Some(follower) = self.follower() {
            follower.reconcile(false).await;
        }
    }

    /// [`Follow::owes`] while the prompt's stream holds the window.
    pub(super) fn owes(&mut self) -> bool {
        self.follower().is_some_and(|follower| follower.owes())
    }

    /// [`Follow::settle`] while the prompt's stream holds the window.
    pub(super) async fn settle(&mut self, input: &str, rows: &[Value]) {
        if let Some(follower) = self.follower() {
            follower.settle(input, rows).await;
        }
    }

    /// The idle window's open stream, if a woken turn was running on it.
    pub(super) fn take_stream(&mut self) -> Option<AdvisoryStream> {
        self.carry.stream.take()
    }

    /// Leave `stream` to the idle window that takes over from here.
    pub(super) fn hand_back(&mut self, stream: AdvisoryStream) {
        self.carry.stream = Some(stream);
    }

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
        let mut carry = std::mem::take(&mut self.carry);
        if let (None, Some(follower)) = (&carry.stream, &mut carry.follower) {
            follower.missed();
        }
        self.loans.send_modify(|loans| {
            loans.baton.put(carry);
            loans.lent -= 1;
        });
    }
}

/// Why one hold of the window ended.
enum Ended {
    /// A prompt borrowed the window, or gave it back meanwhile.
    Lent,
    Lost(String),
    /// Nobody holds the Session any more.
    Released,
}

/// Keeps `session`'s window open while no prompt borrows it.
struct Keeper {
    clients: Arc<ClientSlot>,
    peer: Peer,
    registered: Arc<RegisteredMcp>,
    session: SessionId,
    lease: watch::Sender<Lease>,
    lent: watch::Receiver<Loans>,
    carry: Carry,
}

impl Keeper {
    /// Read the window's events so the service never drops it as a stalled
    /// subscriber, and reopen it whenever it ends, publishing each change on
    /// `lease`. Each loss and each refused reopen is named once per outage. No
    /// idle window is kept while a prompt borrows it.
    async fn keep(mut self) {
        let mut wait = FIRST_REOPEN_WAIT;
        let mut reported = false;
        loop {
            let loans = self.lent.borrow_and_update().clone();
            if loans.lent > 0 {
                if self.carry.follower.is_some() {
                    loans.baton.put(std::mem::take(&mut self.carry));
                }
                self.lease.send_replace(if loans.connected > 0 {
                    Lease::Borrowed
                } else {
                    Lease::Lending
                });
                if self.lent.changed().await.is_err() {
                    return;
                }
                continue;
            }
            if self.carry.follower.is_none() {
                self.carry = loans.baton.take();
            }
            if self.carry.stream.is_none()
                && matches!(*self.lease.borrow(), Lease::Borrowed | Lease::Held)
            {
                self.lease.send_replace(Lease::Lending);
            }
            let lost = match self.hold_once(&mut wait, &mut reported).await {
                Ended::Lost(lost) => lost,
                Ended::Lent => continue,
                Ended::Released => return,
            };
            let first = !std::mem::replace(&mut reported, true);
            if first {
                self.peer.diagnostic(format!(
                    "ACP window on session {} {lost}; retrying",
                    self.session
                ));
            }
            self.registered.forget(&self.session).await;
            self.lease.send_replace(Lease::Lost(lost));
            // A woken turn has no approver until the window is back.
            if first && self.following() {
                continue;
            }
            tokio::select! {
                changed = self.lent.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                () = tokio::time::sleep(wait) => wait = (wait * 2).min(MAX_REOPEN_WAIT),
            }
        }
    }

    fn following(&self) -> bool {
        let follower = self.carry.follower.as_ref();
        follower.is_some_and(|follower| follower.following())
    }

    /// Open the window, unless a prompt handed its stream back, and read it
    /// until it ends or a prompt borrows it.
    async fn hold_once(&mut self, wait: &mut Duration, reported: &mut bool) -> Ended {
        let handed = self.carry.stream.take();
        let connected = handed.is_none();
        let mut stream = match handed {
            Some(stream) => stream,
            None => {
                let opened = tokio::select! {
                    changed = self.lent.changed() => return moved(changed.is_ok()),
                    opened = self.clients.session_window(&self.session) => opened,
                };
                match opened {
                    Ok(stream) => stream,
                    Err(error) => return Ended::Lost(format!("could not open ({error})")),
                }
            }
        };
        self.lease.send_replace(Lease::Held);
        // A new stream says that it is connected. One handed back may have
        // nothing more to say of what its last holder missed.
        if !connected {
            if let Some(held) = self.attend(None).await {
                return self.yielded(held, stream);
            }
        }
        let mut again = Again::default();
        loop {
            let owes = self.carry.follower.as_ref().is_some_and(|f| f.owes());
            let next = tokio::select! {
                biased;
                changed = self.lent.changed() => return self.yielded(changed.is_ok(), stream),
                next = stream.next() => next.map(Some),
                () = again.due(owes) => Ok(None),
            };
            let event = match next {
                Ok(event) => event,
                Err(error) => {
                    if let Some(follower) = &mut self.carry.follower {
                        follower.missed();
                    }
                    return Ended::Lost(format!("ended ({error})"));
                }
            };
            if event.is_some() {
                *wait = FIRST_REOPEN_WAIT;
                *reported = false;
            }
            if let Some(held) = self.attend(event.as_ref()).await {
                return self.yielded(held, stream);
            }
        }
    }

    /// Let the follower see `event`, or without one read what it still owes.
    /// Once the window is wanted it has [`YIELD_WAIT`] to finish, and then the
    /// answer is whether anybody still holds the Session.
    async fn attend(&mut self, event: Option<&AdvisoryEvent>) -> Option<bool> {
        let follower = self.carry.follower.as_mut()?;
        let (held, finished) = {
            let mut seen = match event {
                Some(event) => follower.see(event),
                None => follower.reconcile(true),
            };
            tokio::select! {
                biased;
                () = &mut seen => return None,
                changed = self.lent.changed() => (
                    changed.is_ok(),
                    tokio::time::timeout(YIELD_WAIT, seen).await.is_ok(),
                ),
            }
        };
        if !finished {
            follower.missed();
        }
        Some(held)
    }

    /// The window is wanted: its stream goes along only while a woken turn
    /// runs on it.
    fn yielded(&mut self, held: bool, stream: AdvisoryStream) -> Ended {
        self.carry.stream = self.following().then_some(stream);
        moved(held)
    }
}

fn moved(held: bool) -> Ended {
    if held {
        Ended::Lent
    } else {
        Ended::Released
    }
}

#[cfg(test)]
#[path = "window_tests.rs"]
mod tests;
