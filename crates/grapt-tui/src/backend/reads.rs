//! The periodic reads (permissions, the session catalog and forms) run on
//! their own worker and connection, so a slow answer never holds the protocol
//! loop: the loop prepares each read, keeps pumping frames and publishing
//! views while it runs, and applies the answer when it arrives.
//!
//! Admission is bounded by construction: one request slot and one answer slot
//! per kind, so at most one read of each kind is in flight. A hint that
//! arrives meanwhile is held by its poll and starts exactly one more read
//! after this one settles.
//!
//! The worker also carries one step of a command at a time (see
//! `command_lane`) in its own slot. It is sent before any waiting read, and
//! never waits behind the operator's long requests. One family preview (see
//! `family`) at a time runs on a worker and connection of its own, so a slow
//! preview never holds a command or a read.
use super::forms;
use crate::bridge::{Bridge, ReadPeer};
use grapt_client::{
    Client, ClientError, PeriodicRead, PreparedPreview, PreparedRead, TransportError, WireRequest,
    WireResponse,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::SyncSender,
    Arc, Condvar, Mutex, MutexGuard, PoisonError,
};
use std::time::Duration;
use tokio::time::Instant;

const KINDS: [PeriodicRead; 4] = [
    PeriodicRead::Permissions,
    PeriodicRead::Sessions,
    PeriodicRead::SessionForms,
    PeriodicRead::LocationForms,
];

fn slot(read: PeriodicRead) -> usize {
    match read {
        PeriodicRead::Permissions => 0,
        PeriodicRead::Sessions => 1,
        PeriodicRead::SessionForms => 2,
        PeriodicRead::LocationForms => 3,
    }
}

type Answer = Result<WireResponse, TransportError>;

/// The worker's side: a request and an answer slot per kind, and one for
/// the command.
#[derive(Default)]
struct Slots {
    requests: [Option<(ReadPeer, WireRequest)>; 4],
    answers: [Option<Answer>; 4],
    command: Option<(ReadPeer, WireRequest)>,
    command_answer: Option<Answer>,
    closed: bool,
}

type Shared = Arc<(Mutex<Slots>, Condvar)>;

/// What a read was issued against: its prepared request and scope, and the
/// attachment it was sent on. An answer is applied only while both hold.
struct Ticket {
    prepared: PreparedRead,
    attachment: Arc<AtomicBool>,
}

pub(super) struct Reads {
    shared: Shared,
    in_flight: [Option<Ticket>; 4],
    commanding: bool,
    /// The preview worker's slots: its one request rides the command slot.
    previews: Shared,
    previewing: Option<(PreparedPreview, Arc<AtomicBool>)>,
}

impl std::fmt::Debug for Reads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let in_flight: Vec<_> = KINDS.iter().filter(|read| self.busy(**read)).collect();
        f.debug_struct("Reads")
            .field("in_flight", &in_flight)
            .field("commanding", &self.commanding)
            .field("previewing", &self.previewing.is_some())
            .finish()
    }
}

fn lock(shared: &Shared) -> MutexGuard<'_, Slots> {
    shared.0.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Reads {
    pub(super) fn start(wake: SyncSender<()>) -> Result<Self, std::io::Error> {
        // The read worker's command answers are fenced by the command lane;
        // the preview worker refuses a revoked preview answer itself.
        let spawn = |name: &str, wake: SyncSender<()>, fenced: Fenced| {
            let shared = Shared::default();
            let worker = Arc::clone(&shared);
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || work(&worker, &wake, fenced))
                .map(|_| shared)
        };
        let shared = spawn("tui-r-reads", wake.clone(), Fenced::ByCaller)?;
        // A preview worker that cannot start stops the read worker with it.
        let previews = spawn("tui-r-preview", wake, Fenced::Here).inspect_err(|_| {
            lock(&shared).closed = true;
            shared.1.notify_all();
        })?;
        Ok(Self {
            shared,
            in_flight: Default::default(),
            commanding: false,
            previews,
            previewing: None,
        })
    }

    /// Send one family preview on the worker, behind every other request.
    /// Refused while another is in flight.
    pub(super) fn preview(
        &mut self,
        client: &mut Client<Bridge>,
        prepared: PreparedPreview,
    ) -> Result<(), ClientError> {
        if self.previewing.is_some() {
            return Err(ClientError::NotOffered {
                what: "Another preview is already in progress.",
            });
        }
        let peer = client.peer_mut().read_peer()?;
        let attachment = peer.attachment();
        let mut slots = lock(&self.previews);
        if slots.closed {
            return Err(TransportError::Unavailable {
                reason: "the preview worker stopped".into(),
            }
            .into());
        }
        slots.command = Some((peer, prepared.request.clone()));
        drop(slots);
        self.previews.1.notify_one();
        self.previewing = Some((prepared, attachment));
        Ok(())
    }

    /// The preview and its answer, once it has arrived; no answer when it
    /// came from an attachment since replaced, so the preview is asked again.
    pub(super) fn previewed(
        &mut self,
        client: &mut Client<Bridge>,
    ) -> Option<(PreparedPreview, Option<Answer>)> {
        let answer = lock(&self.previews).command_answer.take()?;
        let (prepared, attachment) = self.previewing.take()?;
        let bridge = client.peer_mut();
        let current = bridge.attachment_current(&attachment);
        // A revoked answer speaks for nothing, nor for the read health.
        if current {
            bridge.read_health.call(&prepared.request, &answer);
        }
        Some((prepared, current.then_some(answer)))
    }

    /// Send one command on the worker; the attachment it is sent on comes
    /// back to fence its answer. Refused while another is in flight.
    pub(super) fn command(
        &mut self,
        client: &mut Client<Bridge>,
        request: WireRequest,
    ) -> Result<Arc<AtomicBool>, ClientError> {
        if self.commanding {
            return Err(ClientError::NotOffered {
                what: "Another command is already in progress.",
            });
        }
        let peer = client.peer_mut().read_peer()?;
        let attachment = peer.attachment();
        let mut slots = lock(&self.shared);
        if slots.closed {
            return Err(TransportError::Unavailable {
                reason: "the read worker stopped".into(),
            }
            .into());
        }
        slots.command = Some((peer, request));
        drop(slots);
        self.shared.1.notify_one();
        self.commanding = true;
        Ok(attachment)
    }

    /// The command's answer, once it has arrived.
    pub(super) fn commanded(&mut self) -> Option<Answer> {
        let answer = lock(&self.shared).command_answer.take();
        self.commanding &= answer.is_none();
        answer
    }

    pub(super) fn busy(&self, read: PeriodicRead) -> bool {
        self.in_flight[slot(read)].is_some()
    }

    /// Start `read` on the worker. `Ok(true)` when there was nothing to ask
    /// and the client already applied that.
    pub(super) fn begin(
        &mut self,
        client: &mut Client<Bridge>,
        read: PeriodicRead,
    ) -> Result<bool, ClientError> {
        if self.busy(read) {
            return Ok(false);
        }
        let Some(prepared) = client.prepare_read(read)? else {
            return Ok(true);
        };
        let peer = client.peer_mut().read_peer()?;
        let attachment = peer.attachment();
        let mut slots = lock(&self.shared);
        if slots.closed {
            return Err(TransportError::Unavailable {
                reason: "the read worker stopped".into(),
            }
            .into());
        }
        slots.requests[slot(read)] = Some((peer, prepared.request.clone()));
        drop(slots);
        self.shared.1.notify_one();
        self.in_flight[slot(read)] = Some(Ticket {
            prepared,
            attachment,
        });
        Ok(false)
    }

    /// Start the form reads that are due. A read with nothing to ask settles
    /// at once.
    pub(super) fn begin_forms(
        &mut self,
        client: &mut Client<Bridge>,
        poll: &mut forms::Poll,
        now: Instant,
    ) -> Result<bool, ClientError> {
        let (mut changed, mut failure) = (false, None);
        for read in poll.due(client, now, |read| self.busy(read)) {
            let started = self.begin(client, read);
            if !matches!(started, Ok(false)) {
                match poll.settled(read, started, now) {
                    Ok(settled) => changed |= settled,
                    Err(error) => failure = failure.or(Some(error)),
                }
            }
        }
        failure.map_or(Ok(changed), Err)
    }

    /// Apply every answer that has arrived and hand each outcome to the poll
    /// that owns its retries. An answer from an attachment that has since been
    /// replaced is discarded and asked again. Returns whether to publish, and
    /// a status line.
    pub(super) fn settle(
        &mut self,
        client: &mut Client<Bridge>,
        polls: (&mut PermissionPoll, &mut CatalogRefresh, &mut forms::Poll),
        now: Instant,
        wake: &SyncSender<()>,
    ) -> (bool, Option<String>) {
        let (mut publish, mut status) = (false, None);
        for read in KINDS {
            let Some(response) = lock(&self.shared).answers[slot(read)].take() else {
                continue;
            };
            let Some(ticket) = self.in_flight[slot(read)].take() else {
                continue;
            };
            let bridge = client.peer_mut();
            bridge.read_health.call(&ticket.prepared.request, &response);
            let applied = if bridge.attachment_current(&ticket.attachment) {
                client.accept_read(ticket.prepared, response)
            } else {
                Ok(false)
            };
            let outcome = match read {
                PeriodicRead::Permissions => polls.0.settled(client, applied, now),
                PeriodicRead::Sessions => polls.1.settled(client, applied, now, wake),
                PeriodicRead::SessionForms | PeriodicRead::LocationForms => {
                    polls.2.settled(read, applied, now)
                }
            };
            match outcome {
                Ok(changed) => publish |= changed,
                Err(error) => {
                    publish = true;
                    if !client.peer_mut().read_health.transient(&error) {
                        status = Some(match read {
                            PeriodicRead::SessionForms | PeriodicRead::LocationForms => {
                                format!("Questions unavailable; last drafts kept: {error}")
                            }
                            _ => error.to_string(),
                        });
                    }
                }
            }
        }
        (publish, status)
    }
}

impl Drop for Reads {
    fn drop(&mut self) {
        for shared in [&self.shared, &self.previews] {
            lock(shared).closed = true;
            shared.1.notify_all();
        }
    }
}

/// Who refuses a command slot's answer that crossed a revoked attachment.
#[derive(Clone, Copy)]
enum Fenced {
    /// The worker, as for every periodic read.
    Here,
    /// The command lane, which fences it to the attachment it was sent on.
    ByCaller,
}

/// The worker: take the command, or else the next filled request slot, send
/// it, and leave the answer in its answer slot. A periodic read's answer is
/// refused here if its attachment was revoked meanwhile, as is the command
/// slot's unless `fenced` leaves that to its caller.
fn work(shared: &Shared, wake: &SyncSender<()>, fenced: Fenced) {
    loop {
        let (index, (peer, request)) = {
            let mut slots = lock(shared);
            loop {
                if slots.closed {
                    return;
                }
                let next = slots.command.take().map(|job| (None, job)).or_else(|| {
                    slots
                        .requests
                        .iter_mut()
                        .enumerate()
                        .find_map(|(index, held)| held.take().map(|job| (Some(index), job)))
                });
                if let Some(next) = next {
                    break next;
                }
                slots = shared.1.wait(slots).unwrap_or_else(PoisonError::into_inner);
            }
        };
        let answer = match (index, fenced) {
            (None, Fenced::ByCaller) => peer.send(&request),
            (Some(_), _) | (None, Fenced::Here) => peer.call(&request),
        };
        let mut slots = lock(shared);
        match index {
            Some(index) => slots.answers[index] = Some(answer),
            None => slots.command_answer = Some(answer),
        }
        drop(slots);
        let _ = wake.try_send(());
    }
}

/// The open permission asks, re-read when the stream hints at a change or a
/// transient failure's retry falls due.
#[derive(Debug, Default)]
pub(super) struct PermissionPoll {
    retry: Option<Instant>,
}

impl PermissionPoll {
    #[cfg(test)]
    pub(super) fn arm_retry_for_test(&mut self, at: Instant) {
        self.retry = Some(at);
    }

    pub(super) fn wait(&self, now: Instant) -> Option<Duration> {
        self.retry.map(|at| at.saturating_duration_since(now))
    }

    pub(super) fn refresh(
        &mut self,
        client: &mut Client<Bridge>,
        reads: &mut Reads,
        now: Instant,
    ) -> Result<bool, ClientError> {
        // A pending resume, or a read already running, leaves the hint raised.
        if client.resume_pending()
            || reads.busy(PeriodicRead::Permissions)
            || !(client
                .peer_mut()
                .authority_dirty
                .swap(false, Ordering::AcqRel)
                | client.take_permission_refresh()
                || self.retry.is_some_and(|at| at <= now))
        {
            return Ok(false);
        }
        self.retry = None;
        let started = reads.begin(client, PeriodicRead::Permissions);
        self.settled(client, started.map(|_| true), now)
    }

    fn settled(
        &mut self,
        client: &mut Client<Bridge>,
        result: Result<bool, ClientError>,
        now: Instant,
    ) -> Result<bool, ClientError> {
        match result {
            Ok(true) => Ok(true),
            // Discarded for its scope: ask again at once.
            Ok(false) => {
                self.retry = Some(now);
                Ok(false)
            }
            Err(error) if client.peer_mut().read_health.transient(&error) => {
                self.retry = Some(now + Duration::from_secs(1));
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }
}

/// Keep catalog-gated activity queued through quiet streams and failed
/// reads: the session catalog's poll, which owns that read's retries.
/// How long a failed catalog read waits before it is asked again.
const RETRY_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
pub(crate) struct CatalogRefresh {
    retry: Option<Instant>,
}

impl CatalogRefresh {
    #[cfg(test)]
    pub(super) fn arm_retry_for_test(&mut self, at: Instant) {
        self.retry = Some(at);
    }

    pub fn wait(&self, now: Instant) -> Option<Duration> {
        self.retry.map(|due| due.saturating_duration_since(now))
    }

    pub(super) fn refresh(
        &mut self,
        client: &mut Client<Bridge>,
        reads: &mut Reads,
        now: Instant,
    ) -> Result<bool, ClientError> {
        // A pending resume, or a read already running, leaves the flag raised.
        if client.resume_pending()
            || reads.busy(PeriodicRead::Sessions)
            || self.retry.is_some_and(|due| now < due)
        {
            return Ok(false);
        }
        // A due retry whose dirty flag already cleared must not stay armed at zero delay.
        self.retry = None;
        if !client
            .peer_mut()
            .sessions_dirty
            .swap(false, Ordering::AcqRel)
        {
            return Ok(false);
        }
        match reads.begin(client, PeriodicRead::Sessions) {
            Ok(_) => Ok(false),
            Err(error) => {
                client.peer_mut().catalog_refreshed(false);
                self.failed(client, error, now)
            }
        }
    }

    /// The catalog read's answer arrived and was applied, or failed.
    pub(super) fn settled(
        &mut self,
        client: &mut Client<Bridge>,
        result: Result<bool, ClientError>,
        now: Instant,
        wake: &SyncSender<()>,
    ) -> Result<bool, ClientError> {
        client
            .peer_mut()
            .catalog_refreshed(matches!(result, Ok(true)));
        match result {
            // Discarded for its scope: raise the flag to ask again.
            Ok(false) => {
                client
                    .peer_mut()
                    .sessions_dirty
                    .store(true, Ordering::Release);
                Ok(false)
            }
            Ok(true) => {
                self.retry = None;
                // The only event may already be retained inside Bridge. Its
                // original reader wake was consumed before this catalog read.
                let _ = wake.try_send(());
                Ok(true)
            }
            Err(error) => self.failed(client, error, now),
        }
    }

    /// The catalog read run inline through the loop's own prepare, accept and
    /// settle steps, so a test drives this retry owner without the worker.
    #[cfg(test)]
    pub(crate) fn refresh_inline(
        &mut self,
        client: &mut Client<Bridge>,
        now: Instant,
        wake: &SyncSender<()>,
    ) -> Result<bool, ClientError> {
        use grapt_client::Transport;
        if client.resume_pending()
            || self.retry.is_some_and(|due| now < due)
            || !client
                .peer_mut()
                .sessions_dirty
                .swap(false, Ordering::AcqRel)
        {
            return Ok(false);
        }
        let applied =
            client
                .prepare_read(PeriodicRead::Sessions)
                .and_then(|prepared| match prepared {
                    Some(prepared) => {
                        let response = client.peer_mut().call(&prepared.request);
                        client.accept_read(prepared, response)
                    }
                    None => Ok(true),
                });
        self.settled(client, applied, now, wake)
    }

    fn failed(
        &mut self,
        client: &mut Client<Bridge>,
        error: ClientError,
        now: Instant,
    ) -> Result<bool, ClientError> {
        client
            .peer_mut()
            .sessions_dirty
            .store(true, Ordering::Release);
        self.retry = Some(now + RETRY_DELAY);
        Err(error)
    }
}
