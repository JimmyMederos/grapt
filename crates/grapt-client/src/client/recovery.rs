//! Incremental durable recovery stays in the existing DTO controller. The
//! transport owns pending I/O; this module owns paging and bounded retry.

use super::*;
use std::time::Duration;

const RETRY_MIN: Duration = Duration::from_millis(250);
/// The longest wait between reconnect attempts; recovery after a restart
/// can take this long beyond the moment the service is ready again.
pub const RECONNECT_RETRY_MAX: Duration = Duration::from_secs(4);
const RETRY_MAX: Duration = RECONNECT_RETRY_MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionStatus {
    Live,
    Reconnecting,
    Offline,
}

#[derive(Debug)]
pub(super) struct Recovery {
    pub(super) started: tokio::time::Instant,
    subscription_pending: bool,
    subscription_due: Duration,
    subscription_delay: Duration,
    pub(super) history: Option<History>,
    /// A cue that the selected Session's queue changed arrived while its
    /// queued-input read was on the wire: that answer may predate the
    /// change, so one more read follows it. Cleared when a read is sent.
    queued_followup: bool,
    history_due: Duration,
    history_delay: Duration,
    /// The walk toward older history behind the installed tail, if any.
    pub(super) backfill: Option<super::history::Backfill>,
    /// How much history before the tail the selected session holds.
    pub(super) older: super::history::OlderHistory,
    /// Counts tail reads. A backfill reply carries the generation it was
    /// started under, so a restarted read of the same session fences it out.
    pub(super) generation: u64,
    /// The service is too old for this client: what it lacks. Terminal, so
    /// recovery never opens another stream against it.
    pub(super) too_old: Option<&'static str>,
}

impl Default for Recovery {
    fn default() -> Self {
        Self {
            started: tokio::time::Instant::now(),
            subscription_pending: false,
            subscription_due: Duration::ZERO,
            subscription_delay: RETRY_MIN,
            history: None,
            queued_followup: false,
            history_due: Duration::ZERO,
            history_delay: RETRY_MIN,
            backfill: None,
            older: super::history::OlderHistory::default(),
            generation: 0,
            too_old: None,
        }
    }
}

/// A re-read after a terminal or a reconnect: the permission list, then the
/// newest page, installed as the tail the moment it decodes — a closed stream
/// can mean a cancelled ask, so the install carries the list read with it.
/// Older history is the background walk's, so a slow or refused older page
/// never holds the tail or the live frames behind it.
#[derive(Debug)]
pub(super) struct History {
    session: SessionWireId,
    permissions: bool,
    messages: bool,
    pub(super) pending: bool,
    /// The acknowledgment count when the permission list was asked for: a
    /// reply acknowledged since makes that list older than the open asks.
    acknowledged: u64,
}

impl ClientError {
    pub(crate) fn is_transient(&self) -> bool {
        match self {
            Self::Transport(error) => error.is_transient(),
            Self::Status { status, .. } => matches!(status, 408 | 429 | 500 | 502 | 503 | 504),
            Self::RewindUnconfirmed
            | Self::UndoUnconfirmed
            | Self::Projection(_)
            | Self::FormInvalidAnswer { .. }
            | Self::Refused { .. }
            | Self::Body { .. }
            | Self::GrantRevokeBody(_)
            | Self::NoSelection
            | Self::Preset(_)
            | Self::NoProject
            | Self::Mcp(_)
            | Self::InvalidInput(_)
            | Self::Worktree(_)
            | Self::NotOffered { .. }
            | Self::ReasoningEffort(_)
            | Self::NotEnabled
            | Self::SelectionIncomplete
            | Self::Unconfirmed
            | Self::UnconfirmedEdit
            | Self::EarlierSubmitted
            | Self::NoUnconfirmedPrompt
            | Self::InputIdentityUnavailable
            | Self::UnconfirmedElsewhere { .. }
            | Self::Wire(_) => false,
        }
    }
}

impl<C: Connection> Client<C> {
    /// Sleep until recovery needs another pump; a healthy quiet client has no timer.
    pub fn recovery_wait(&self) -> Option<Duration> {
        self.recovery_wait_at(self.recovery.started.elapsed())
    }

    /// Uses the same monotonic epoch as `pump_at`.
    pub fn recovery_wait_at(&self, now: Duration) -> Option<Duration> {
        let poll = Duration::from_millis(10);
        // A service refused as too old is never read or subscribed again, and
        // the reads the pump owns settled with the refusal: only a request its
        // host polls still waits, to settle at its next poll.
        if self.recovery.too_old.is_some() {
            return self.operator_request_pending().then_some(poll);
        }
        let subscription = self.subscription_wait(now);
        let history =
            if self.preset_pending() {
                Some(poll)
            } else if self.resume_pending() {
                // The handshake deadline is observed without spinning, and a
                // queued History is held, not due.
                Some(poll)
            } else if let Some(history) = &self.recovery.history {
                Some(if history.pending || self.waiting_for_mode() {
                    poll
                } else {
                    Duration::ZERO
                })
            } else if self.selected.is_some()
                && (!self.stream.cursor.state().is_live() || !self.connection.subscribed())
            {
                Some(self.recovery.history_due.saturating_sub(now))
            } else {
                self.recovery.backfill.as_ref().map(|walk| {
                    if walk.pending {
                        poll
                    } else {
                        Duration::ZERO
                    }
                })
            };
        // Tool acquisition has its own incremental socket. Progress events may
        // stop before its reply arrives, so it must keep the quiet backend awake.
        let tools = self.stream.tool_refresh.as_ref().map(|_| poll);
        let commands = self.commands_pending().then_some(poll);
        let catalog =
            (self.catalog_pending() || self.catalog_refresh.reading_repository()).then_some(poll);
        subscription
            .into_iter()
            .chain(history)
            .chain(tools)
            .chain(commands)
            .chain(catalog)
            .chain(self.operator_request_pending().then_some(poll))
            .chain(self.mcp_catalog_pending().then_some(poll))
            .min()
    }

    pub fn connection_status(&self) -> ConnectionStatus {
        if self.connection.subscribed() {
            ConnectionStatus::Live
        } else if self.recovery.subscription_pending {
            ConnectionStatus::Reconnecting
        } else {
            ConnectionStatus::Offline
        }
    }

    /// Keep the event stream recovering when nothing pumps this client yet:
    /// a startup still attaching its Session needs a live stream before its
    /// reads can pass. True when a replacement installed.
    pub fn reconnect_stream(&mut self) -> Result<bool, ClientError> {
        self.refused()?;
        self.reconnect(self.recovery.started.elapsed())
    }

    /// How long until [`Self::reconnect_stream`] has more to do: `None`
    /// while subscribed, or once the service was refused as too old.
    pub fn reconnect_wait(&self) -> Option<Duration> {
        if self.recovery.too_old.is_some() {
            return None;
        }
        self.subscription_wait(self.recovery.started.elapsed())
    }

    fn subscription_wait(&self, now: Duration) -> Option<Duration> {
        (!self.connection.subscribed()).then(|| {
            if self.recovery.subscription_pending {
                Duration::from_millis(10)
            } else {
                self.recovery.subscription_due.saturating_sub(now)
            }
        })
    }

    /// The subscription half of recovery: start, advance or back off one
    /// reconnect. True when a replacement installed.
    fn reconnect(&mut self, now: Duration) -> Result<bool, ClientError> {
        if self.connection.subscribed() {
            return Ok(false);
        }
        let result = if self.recovery.subscription_pending {
            self.connection.poll_reconnect()
        } else if now >= self.recovery.subscription_due {
            self.stream_replaced();
            // Each subscribe offers the frontier only while a resume is pending.
            self.offer_resume();
            self.connection.begin_reconnect()
        } else {
            return Ok(false);
        };
        match result {
            Ok(None) => self.recovery.subscription_pending = true,
            Ok(Some(true)) => {
                self.recovery.subscription_pending = false;
                self.recovery.subscription_delay = RETRY_MIN;
                return Ok(true);
            }
            Ok(Some(false)) => self.defer_subscription(now),
            Err(error) if error.is_transient() => self.defer_subscription(now),
            Err(TransportError::ServerTooOld { missing }) => {
                return Err(self.settle_refused(missing));
            }
            Err(error) => return Err(error.into()),
        }
        Ok(false)
    }

    pub(super) fn recover(&mut self, now: Duration) -> Result<bool, ClientError> {
        let mut changed = self.reconnect(now)?;
        if self.preset_pending() {
            return Ok(changed);
        }
        if self
            .recovery
            .history
            .as_ref()
            .is_some_and(|h| Some(&h.session) != self.selected.as_ref())
        {
            self.connection.cancel_read();
            self.recovery.history = None;
            self.recovery.history_due = Duration::ZERO;
        }
        // A pending resume defers its history read until the first frame.
        if !self.history_blocks_stream()
            && (!self.stream.cursor.state().is_live() || !self.connection.subscribed())
            && now >= self.recovery.history_due
            && !self.resume_pending()
        {
            self.request_history();
        }
        // A pending resume starts no queued History; the reconnect above
        // still runs, and the queued read starts once after the answer.
        if self.resume_pending() {
            return Ok(changed);
        }
        match self.advance_history(now) {
            Ok(updated) => changed |= updated,
            // This owner advances GET reads only. A reply lost after sending
            // one still needs bounded recovery even when its cursor was live.
            Err(error)
                if error.is_transient()
                    || matches!(
                        error,
                        ClientError::Transport(ref source) if source.is_after_send()
                    ) =>
            {
                self.connection.cancel_read();
                self.recovery.history = None;
                self.recovery.history_due = now.saturating_add(self.recovery.history_delay);
                self.recovery.history_delay =
                    self.recovery.history_delay.saturating_mul(2).min(RETRY_MAX);
                self.stream.cursor.stream_closed();
                changed = true;
            }
            Err(error) => return Err(error),
        }
        Ok(changed)
    }

    pub(super) fn request_history(&mut self) {
        if self.history_blocks_stream() {
            return;
        }
        if self
            .recovery
            .history
            .take()
            .is_some_and(|history| history.pending)
        {
            // A fresh input/terminal supersedes an older preview read.
            self.connection.cancel_read();
        }
        if let Some(session) = self.selected.clone() {
            self.begin_tail();
            self.recovery.history = Some(History {
                session,
                permissions: true,
                messages: true,
                pending: false,
                acknowledged: self.acknowledged,
            });
        }
    }

    pub(super) fn history_blocks_stream(&self) -> bool {
        self.recovery
            .history
            .as_ref()
            .is_some_and(|history| history.permissions || history.messages)
    }

    /// Cancel an in-flight history read when its stream ends or is replaced so
    /// a pre-disconnect snapshot cannot install over an unproven position.
    pub(super) fn cancel_pending_history(&mut self) {
        if self
            .recovery
            .history
            .as_mut()
            .is_some_and(|history| std::mem::replace(&mut history.pending, false))
        {
            self.connection.cancel_read();
            self.drop_resume();
        }
    }

    /// The queued snapshot read is waiting for the stream's first frame, so
    /// that stream must be read until it arrives.
    pub(super) fn waiting_for_mode(&self) -> bool {
        !self.stream.positions.proven
            && self
                .recovery
                .history
                .as_ref()
                .is_some_and(|history| !history.pending && history.messages)
    }

    pub(super) fn defer_queued_inputs(&mut self) {
        if !self.history_blocks_stream()
            && self
                .recovery
                .history
                .take()
                .is_some_and(|history| history.pending)
        {
            self.connection.cancel_read();
        }
    }

    pub(super) fn request_queued_inputs(&mut self, session: &SessionWireId) {
        if self.selected.as_ref() == Some(session) {
            if self
                .recovery
                .history
                .as_ref()
                .is_some_and(|history| history.pending)
            {
                self.connection.cancel_read();
            }
            self.yield_backfill();
            // Optional presentation follows the installed tail on the existing
            // read lane, while live frames and the composer remain responsive.
            self.recovery.history = Some(History {
                session: session.clone(),
                permissions: false,
                messages: false,
                pending: false,
                acknowledged: self.acknowledged,
            });
        }
    }

    /// Read `session`'s queued inputs after a cue that they changed, and say
    /// whether a read will see the change. A read already on the wire may
    /// have been answered before it, so one more follows that read; a read
    /// not yet sent sees the change itself.
    pub(super) fn cue_queued_inputs(&mut self, session: &SessionWireId, listed: bool) -> bool {
        match &self.recovery.history {
            None if listed => {
                self.request_queued_inputs(session);
                true
            }
            Some(history)
                if history.pending
                    && !history.permissions
                    && !history.messages
                    && history.session == *session =>
            {
                self.recovery.queued_followup = true;
                true
            }
            _ => false,
        }
    }

    /// Send the read a cue asked for once the read it arrived during lands.
    fn follow_queued_read(&mut self, session: &SessionWireId) {
        if std::mem::take(&mut self.recovery.queued_followup) && self.recovery.history.is_none() {
            self.request_queued_inputs(session);
        }
    }

    fn defer_subscription(&mut self, now: Duration) {
        self.recovery.subscription_pending = false;
        self.recovery.subscription_due = now.saturating_add(self.recovery.subscription_delay);
        self.recovery.subscription_delay = self
            .recovery
            .subscription_delay
            .saturating_mul(2)
            .min(RETRY_MAX);
    }

    fn advance_history(&mut self, now: Duration) -> Result<bool, ClientError> {
        // Embedded reads may finish immediately. Socket reads always yield
        // after starting one, so one iteration opens at most one read.
        for _ in 0..3 {
            let Some(mut history) = self.recovery.history.take() else {
                return Ok(false);
            };
            // The snapshot waits, bounded, for this stream's first frame: a
            // read before the subscription is open could miss what it carries.
            if !history.permissions && history.messages {
                if history.pending && !self.stream.positions.proven {
                    self.connection.cancel_read();
                    history.pending = false;
                    self.drop_resume();
                }
                if !history.pending && !self.first_frame_seen(now) {
                    self.recovery.history = Some(history);
                    return Ok(false);
                }
            }
            let operation = if history.permissions {
                Operation::Permission(PermissionOperation::RequestList)
            } else if history.messages {
                Operation::Session(SessionOperation::Snapshot)
            } else {
                Operation::Session(SessionOperation::PendingList)
            };
            let response = if history.pending {
                self.connection.poll_read()
            } else {
                let request = if history.permissions {
                    history.acknowledged = self.acknowledged;
                    WireRequest::new(operation, None, None)?
                } else {
                    WireRequest::new(operation, Some(&history.session), None)?
                };
                if operation == Operation::Session(SessionOperation::PendingList) {
                    // Sent now, this read sees every change cued before it.
                    self.recovery.queued_followup = false;
                }
                self.connection.begin_read(&request)
            };
            let response = match response {
                Ok(response) => response,
                Err(error) if operation == Operation::Session(SessionOperation::PendingList) => {
                    self.connection.cancel_read();
                    self.queued_inputs_unavailable(&history.session, error.into());
                    self.follow_queued_read(&history.session);
                    return Ok(true);
                }
                Err(error) => return Err(error.into()),
            };
            let Some(response) = response else {
                history.pending = true;
                self.recovery.history = Some(history);
                return Ok(false);
            };
            history.pending = false;
            if operation == Operation::Session(SessionOperation::PendingList) {
                let result = self
                    .accept_response(operation, response)
                    .and_then(|bytes| self.install_queued_inputs(&history.session, &bytes));
                if let Err(error) = result {
                    self.queued_inputs_unavailable(&history.session, error);
                }
                self.follow_queued_read(&history.session);
                return Ok(true);
            }
            let accepted = self.accept_response(operation, response);
            // A service that no longer has the Session, as a replacement may
            // not, answers its snapshot 404 once: the Session is forgotten,
            // not re-read on every recovery.
            if operation == Operation::Session(SessionOperation::Snapshot)
                && matches!(
                    &accepted,
                    Err(ClientError::Status { status: 404, .. }
                        | ClientError::Refused { status: 404, .. })
                )
            {
                self.forget_session(&history.session);
            }
            let bytes = accepted.map_err(|error| self.latch_too_old(error))?;
            if history.permissions {
                // A reply acknowledged while the list was read is newer than
                // it: the host re-reads on its fenced lane instead.
                if history.acknowledged == self.acknowledged {
                    self.accept_permissions(bytes)?;
                } else {
                    self.reads.permissions_stale = true;
                }
                history.permissions = false;
                self.recovery.history = Some(history);
                continue;
            }
            if history.messages {
                self.install_snapshot(&history.session, &bytes)?;
                self.recovery.history_delay = RETRY_MIN;
                self.recovery.history_due = now.saturating_add(Duration::from_secs(1));
                history.messages = false;
                self.recovery.history = Some(history);
                continue;
            }
        }
        Ok(true)
    }
}
