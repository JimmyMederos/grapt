//! Timed quit confirmation for the native backend.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/
//! Grapt: injected elapsed time and an acknowledged normal Session interrupt.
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
    stopping: Option<(Duration, mpsc::Receiver<Result<(), String>>)>,
}

impl Quit {
    pub fn hint(&self) -> Option<&'static str> {
        if self.waiting() {
            Some("Stopping session before exit…")
        } else {
            self.armed.map(|_| HINT)
        }
    }

    pub fn waiting(&self) -> bool {
        self.local_exit || self.stopping.is_some() || self.closing.is_some()
    }

    pub fn disarm(&mut self) {
        self.armed = None;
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
        send_quit: impl FnOnce(mpsc::SyncSender<Result<(), String>>) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.unattached {
            self.disarm();
            self.local_exit = true;
            return Ok(());
        }
        if self.stopping.is_none() {
            let (reply, result) = mpsc::sync_channel(1);
            send_quit(reply)?;
            self.disarm();
            self.stopping = Some((now.saturating_add(STOP_TIMEOUT), result));
        }
        Ok(())
    }

    pub(crate) fn close_console_with(
        &mut self,
        now: Duration,
        send_quit: impl FnOnce(mpsc::SyncSender<Result<(), String>>) -> Result<(), String>,
    ) {
        self.closing
            .get_or_insert(now.saturating_add(CONSOLE_GRACE));
        self.disarm();
        let _ = self.request_with(now, send_quit);
    }

    pub(crate) fn poll_with(
        &mut self,
        now: Duration,
        send_quit: impl FnOnce(mpsc::SyncSender<Result<(), String>>) -> Result<(), String>,
    ) -> Option<Result<(), String>> {
        if std::mem::take(&mut self.local_exit) {
            return Some(Ok(()));
        }
        if let Some(until) = self.closing {
            if now >= until {
                self.stopping = None;
                return Some(Err(
                    "Console closing: session stop acknowledgement timed out".into(),
                ));
            }
            if self.stopping.is_none() && self.request_with(now, send_quit).is_err() {
                return None;
            }
        }
        let (until, reply) = self.stopping.as_ref()?;
        let result = match reply.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) if now < *until => return None,
            Err(mpsc::TryRecvError::Empty) => {
                Err("Stopping session timed out; terminal kept open".into())
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("Session stop was not confirmed; terminal kept open".into())
            }
        };
        self.stopping = None;
        Some(result)
    }
}

#[cfg(test)]
mod tests;
