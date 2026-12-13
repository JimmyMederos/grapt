//! Timed quit confirmation for the native backend.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/
//! Grapt: injected elapsed time and an acknowledged normal Session interrupt.
use crate::backend::{QuitError, QuitReply, SendError};
use std::{sync::mpsc, time::Duration};

const CONFIRM: Duration = Duration::from_millis(1500);
// Quit may wait for an earlier resume stop, then confirm its own stop.
// Include both 60-second requests, identity preflights and reply delivery.
const STOP_TIMEOUT: Duration = Duration::from_secs(135);
// An unavoidable close gets a bounded window to confirm its stop, on every
// platform that can report one: a Windows console event or a Unix signal.
const CONSOLE_GRACE: Duration = Duration::from_secs(4);
pub const HINT: &str = "Press Ctrl+C again to exit";

#[derive(Default)]
pub struct Quit {
    armed: Option<Duration>,
    unattached: bool,
    local_exit: bool,
    closing: Option<Duration>,
    stopping: Option<(Duration, mpsc::Receiver<Result<(), QuitError>>)>,
    /// A confirmed quit whose stop was never sent, or failed: the user who
    /// asked to leave is one Ctrl+C from the door.
    unconfirmed: bool,
}

impl Quit {
    pub fn hint(&self) -> Option<&'static str> {
        if self.closing() || self.local_exit {
            Some("Stopping session before exit…")
        } else if self.stopping.is_some() {
            Some("Stopping session before exit… Ctrl+C exits now")
        } else if self.unconfirmed {
            Some("Session stop not confirmed · Ctrl+C exits now")
        } else {
            self.armed.map(|_| HINT)
        }
    }

    pub fn waiting(&self) -> bool {
        self.local_exit || self.stopping.is_some() || self.closing.is_some()
    }

    pub fn disarm(&mut self) {
        self.armed = None;
        self.unconfirmed = false;
    }

    /// Whether the user may leave without the stop they asked for: one is
    /// still waiting, or it could not even be sent. Nothing may keep the user
    /// in a terminal they asked to leave.
    pub fn can_force(&self) -> bool {
        self.closing.is_none() && (self.stopping.is_some() || self.unconfirmed)
    }

    /// Leave now, reporting that the stop was not confirmed.
    pub fn force(&mut self, now: Duration) {
        self.disarm();
        self.closing = Some(self.closing.map_or(now, |until| until.min(now)));
    }

    pub fn tick(&mut self, now: Duration) -> bool {
        if self.armed.is_some_and(|until| now >= until) {
            self.disarm();
            true
        } else {
            false
        }
    }

    pub fn backend_failed(&mut self, unattached: bool) {
        self.unattached = unattached;
    }

    pub fn closing(&self) -> bool {
        self.closing.is_some()
    }

    pub(crate) fn confirm_or_arm(&mut self, now: Duration) -> bool {
        if self.armed.is_some_and(|until| now < until) {
            self.disarm();
            true
        } else {
            self.armed = Some(now.saturating_add(CONFIRM));
            false
        }
    }

    pub(crate) fn request_with(
        &mut self,
        now: Duration,
        send_quit: impl FnOnce(QuitReply) -> Result<(), SendError>,
    ) -> Result<(), SendError> {
        if self.unattached {
            self.disarm();
            self.local_exit = true;
            return Ok(());
        }
        if self.stopping.is_none() {
            let (reply, result) = mpsc::sync_channel(1);
            if let Err(error) = send_quit(reply) {
                self.disarm();
                self.unconfirmed = true;
                return Err(error);
            }
            self.disarm();
            self.stopping = Some((now.saturating_add(STOP_TIMEOUT), result));
        }
        Ok(())
    }

    pub(crate) fn close_console_with(
        &mut self,
        now: Duration,
        send_quit: impl FnOnce(QuitReply) -> Result<(), SendError>,
    ) {
        self.closing
            .get_or_insert(now.saturating_add(CONSOLE_GRACE));
        self.disarm();
        let _ = self.request_with(now, send_quit);
    }

    pub(crate) fn poll_with(
        &mut self,
        now: Duration,
        send_quit: impl FnOnce(QuitReply) -> Result<(), SendError>,
    ) -> Option<Result<(), QuitError>> {
        if std::mem::take(&mut self.local_exit) {
            return Some(Ok(()));
        }
        if let Some(until) = self.closing {
            if now >= until {
                self.stopping = None;
                return Some(Err(QuitError::Unconfirmed));
            }
            if self.stopping.is_none() && self.request_with(now, send_quit).is_err() {
                return None;
            }
        }
        let (until, reply) = self.stopping.as_ref()?;
        let result = match reply.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) if now < *until => return None,
            Err(mpsc::TryRecvError::Empty) => Err(QuitError::TimedOut),
            Err(mpsc::TryRecvError::Disconnected) => Err(QuitError::ReplyLost),
        };
        self.stopping = None;
        // However fast a stop failed (a dead service refuses in under a
        // millisecond), the next Ctrl+C leaves instead of asking again. A
        // running import is refused on purpose: leaving would cut it short.
        self.unconfirmed = match &result {
            Ok(()) | Err(QuitError::ImportRunning) => false,
            Err(
                QuitError::Stop(_)
                | QuitError::EarlierStop(_)
                | QuitError::Unconfirmed
                | QuitError::TimedOut
                | QuitError::ReplyLost,
            ) => true,
        };
        Some(result)
    }
}

#[cfg(test)]
mod tests;
