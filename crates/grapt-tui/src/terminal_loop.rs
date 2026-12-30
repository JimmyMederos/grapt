//! Terminal input, backend updates and frame pacing.
mod update;
use crate::{
    backend::{self, Backend},
    clipboard, console,
    keys::{self, edits_composer, history_request},
    mouse, notify, output, pacing, present, startup_input,
    ui::Ui,
};
use crossterm::event::{Event, KeyEvent, KeyEventKind, MouseEvent};
use pacing::INTERVAL as FRAME_INTERVAL;
use ratatui::{backend::CrosstermBackend, Terminal};
use std::{cell::Cell, io, sync::mpsc};
use tokio::time::Instant;
#[cfg(test)]
pub(super) use update::deliver;

/// Why the terminal loop ended without a confirmed quit.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LoopError {
    #[error("Disconnected ({0}). Check the service and relaunch.")]
    Startup(#[source] backend::Failure),
    #[error("{0}")]
    Send(#[from] backend::SendError),
    #[error("{0}")]
    Quit(#[from] backend::QuitError),
}

type Screen<'a> = Terminal<CrosstermBackend<output::Output<'a, output::TerminalOutput>>>;

pub(super) struct TerminalLoop<'a> {
    pub(super) ui: Ui,
    pub(super) terminal: Screen<'a>,
    pub(super) capture: crate::transcript::profile::Capture,
    pub(super) bytes: &'a Cell<u64>,
    pub(super) batch: &'a output::Batch,
    pub(super) input: startup_input::Input,
    pub(super) input_started: Instant,
    pub(super) notifier: notify::Notifier,
    pub(super) console: console::Listener,
    pub(super) access: &'a console::Access,
    pub(super) backend: &'a Backend,
    pub(super) wake: mpsc::SyncSender<()>,
    pub(super) notification: mpsc::Receiver<()>,
    pub(super) presenter: present::Presenter,
    pub(super) clipboard: clipboard::Worker,
    pub(super) editor: crate::external_editor::Slot,
    pub(super) dirty: bool,
    pub(super) refresh_connections: bool,
    pub(super) last: Instant,
    pub(super) typing_pause: pacing::TypingPause,
}

#[derive(Default)]
struct InputBatch {
    edited: bool,
    other_input: bool,
    drained: bool,
}

impl TerminalLoop<'_> {
    pub(super) fn run(mut self) -> Result<(), LoopError> {
        let mut guard = PanicClose::new(self.backend);
        loop {
            crate::transcript::profile::iteration();
            self.poll_console();
            self.refresh_connections();
            let previously_dirty = self.dirty;
            // Keys typed while an editor owns the terminal stay queued for after it.
            let mut observed = if self.editor.active() {
                InputBatch::default()
            } else {
                self.read_input()?
            };
            self.hand_off_draft();
            self.dirty |= crate::ui_ops::usage::request_history(&mut self.ui, self.backend);
            self.refresh_after_input();
            if !self.echo_input(&observed, previously_dirty) {
                continue;
            }
            self.advance_launch(observed.drained);
            self.poll_update()?;
            self.advance_projection();
            let now = Instant::now();
            if let Some(exit) = self.advance(now, &mut observed.other_input) {
                guard.disarm();
                self.editor.cancel();
                if self.ui.quit.closing() {
                    // Ratatui Drop may show the cursor and BufWriter Drop may flush.
                    // Leave the unusable terminal alone on imminent process exit.
                    std::mem::forget(self.terminal);
                }
                return exit.map_err(LoopError::from);
            }
            if self.paint(now, observed.other_input) {
                self.wait_for_work(now);
            }
        }
    }

    fn poll_console(&mut self) {
        if let Some(event) = self.console.poll() {
            match event.intent() {
                // Ctrl+C in the cooked terminal reaches the whole foreground
                // group; while the editor owns the terminal it is the editor's.
                crate::console::Intent::Interrupt if self.editor.active() => {}
                crate::console::Intent::Interrupt => {
                    crate::ui_ops::quit::console_interrupt(
                        &mut self.ui,
                        self.backend,
                        self.input_started.elapsed(),
                    );
                }
                crate::console::Intent::Close { terminal_kept } => {
                    self.editor.cancel();
                    if !terminal_kept {
                        self.access.close();
                    }
                    self.ui.launch.cancel();
                    crate::ui_ops::quit::close_console(
                        &mut self.ui.quit,
                        self.backend,
                        self.input_started.elapsed(),
                    );
                }
            }
            self.dirty = true;
        }
    }

    fn refresh_connections(&mut self) {
        let (connections_changed, refresh_models) = self.ui.connect.poll();
        self.dirty |= connections_changed;
        if connections_changed {
            self.ui.clipboard.reset();
        }
        if let Some(notice) = self.ui.connect.notice.take() {
            self.ui.notices.edit().service(notice);
        }
        self.refresh_connections |= refresh_models;
        if self.refresh_connections {
            self.backend.updates.request_refresh();
            let _ = self.backend.wake.try_send(());
            self.refresh_connections = false;
        }
    }

    fn read_input(&mut self) -> Result<InputBatch, backend::SendError> {
        let mut observed = InputBatch::default();
        // Input has its own bounded queue and is always consumed before model data.
        for _ in 0..128 {
            let value = match self.input.try_recv() {
                Ok(value) => value,
                Err(mpsc::TryRecvError::Empty) => {
                    observed.drained = true;
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    observed.drained = true;
                    self.input_closed();
                    break;
                }
            };
            let _ = self.wake.try_send(());
            if self.ui.quit.closing() {
                continue;
            }
            if self.handle_input(value, &mut observed)? {
                self.dirty |= crate::ui_ops::clipboard::poll(
                    &mut self.clipboard,
                    &mut self.ui,
                    self.input_started.elapsed(),
                );
            }
        }
        Ok(observed)
    }

    /// The input owner has stopped and nothing can type into this seat again.
    ///
    /// Its last report, if it had one, was already shown. Staying open would
    /// leave a window no key can reach, so this closes like a console close,
    /// but the terminal may still be on screen and is restored on the way out.
    fn input_closed(&mut self) {
        if self.ui.quit.closing() {
            return;
        }
        self.ui.launch.cancel();
        crate::ui_ops::quit::close_console(
            &mut self.ui.quit,
            self.backend,
            self.input_started.elapsed(),
        );
        self.dirty = true;
    }

    fn handle_input(
        &mut self,
        value: Result<Event, startup_input::InputError>,
        observed: &mut InputBatch,
    ) -> Result<bool, backend::SendError> {
        if let Ok(event) = &value {
            self.notifier
                .set_enabled(self.ui.preferences.values.notifications);
            self.notifier.input(event, self.input_started.elapsed());
        }
        match value {
            Err(error) => {
                self.ui.launch.cancel();
                self.ui.status = error.to_string();
                observed.other_input = true;
                self.dirty = true;
            }
            Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                return self.handle_key(key, observed);
            }
            Ok(Event::Paste(text)) => {
                self.ui.chords.cancel();
                self.ui.cancel_mouse();
                if self.ui.quit.waiting() {
                    return Ok(false);
                }
                self.ui.quit.disarm();
                if keys::paste(&text, &mut self.ui) {
                    observed.edited = true;
                } else {
                    observed.other_input = true;
                }
                self.dirty = true;
            }
            Ok(Event::FocusLost) => {
                self.ui.chords.cancel();
                self.ui.cancel_mouse();
                self.ui.selection.clear();
                self.ui.clipboard.reset();
                observed.other_input = true;
                self.dirty = true;
            }
            Ok(Event::Resize(width, height)) => {
                self.ui.cancel_mouse();
                self.ui.transcript.invalidate_hits();
                self.ui.selection.clear();
                self.presenter = present::Presenter::default();
                if let Err(error) = self
                    .terminal
                    .resize(ratatui::layout::Rect::new(0, 0, width, height))
                {
                    if self.write_failed(error) {
                        return Ok(false);
                    }
                }
                self.dirty = true;
                observed.other_input = true;
            }
            Ok(Event::Mouse(event)) => self.handle_mouse(event, observed),
            _ => {}
        }
        Ok(true)
    }

    fn handle_key(
        &mut self,
        key: KeyEvent,
        observed: &mut InputBatch,
    ) -> Result<bool, backend::SendError> {
        self.ui.cancel_mouse();
        if self.ui.selection.pressed() {
            self.ui.selection.clear();
            observed.other_input = true;
        }
        if let Some(exit) = crate::ui_ops::quit::key(
            key,
            &mut self.ui,
            self.backend,
            self.input_started.elapsed(),
        ) {
            self.ui.chords.cancel();
            if exit {
                if let Err(error) = crate::ui_ops::quit::request(
                    &mut self.ui.quit,
                    self.backend,
                    self.input_started.elapsed(),
                ) {
                    self.ui.status = error.to_string();
                }
            }
            observed.other_input = true;
            self.dirty = true;
            return Ok(false);
        }
        let composer_key =
            !self.ui.input_owned() && !self.ui.transcript.tools_focused() && edits_composer(key);
        observed.edited |= composer_key;
        observed.other_input |= !composer_key;
        if keys::handle_at(
            key,
            &mut self.ui,
            self.backend,
            self.input_started.elapsed(),
        )? {
            self.ui.launch.cancel();
            if let Err(error) = crate::ui_ops::quit::request(
                &mut self.ui.quit,
                self.backend,
                self.input_started.elapsed(),
            ) {
                self.ui.status = error.to_string();
            }
        }
        self.dirty = true;
        Ok(true)
    }

    fn handle_mouse(&mut self, event: MouseEvent, observed: &mut InputBatch) {
        if matches!(event.kind, crossterm::event::MouseEventKind::Down(_)) {
            self.ui.chords.cancel();
        }
        if event.kind == crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left)
            && self.ui.transcript.dragging_scrollbar()
        {
            self.capture.pointer();
        }
        let grabbed = self.ui.transcript.dragging_scrollbar();
        if mouse::handle(event, &mut self.ui) {
            observed.other_input = true;
            self.dirty = true;
        }
        crate::keys::modal::send_clicked(&mut self.ui, self.backend);
        if !grabbed && self.ui.transcript.dragging_scrollbar() && self.ui.navigation.loading() {
            history_request(
                &mut self.ui,
                self.backend,
                grapt_client::client::HistoryMove::Cancel,
            );
        }
        self.presenter.capture_selection(&mut self.ui);
        if let Some(action) = self.ui.switcher.action.take() {
            crate::ui_ops::crew::perform_agent_action(&mut self.ui, self.backend, action);
        }
    }

    /// Start a requested editor, or take the terminal back from one that ended.
    fn hand_off_draft(&mut self) {
        if std::mem::take(&mut self.ui.input.editor_requested) {
            if self.output_stalled() {
                self.ui.status =
                    "Terminal output is stalled; wait for it to drain before opening the editor"
                        .into();
                self.dirty = true;
                return;
            }
            let draft = match self.ui.input.outgoing_draft() {
                Ok(text) => text,
                Err(error) => {
                    self.ui.status = error.into();
                    self.dirty = true;
                    return;
                }
            };
            // The last frame lands before the terminal is released.
            let started = io::Write::flush(self.terminal.backend_mut())
                .map_err(crate::external_editor::EditorError::Release)
                .and_then(|()| {
                    let (input, wake) = (&self.input, &self.wake);
                    self.editor.start(draft, input, wake, &mut self.notifier)
                });
            self.dirty = true;
            // A launch can fail after it released the screen and entered it
            // again blank, so every cell is painted again.
            if let Err(error) = started {
                self.ui.status = error.to_string();
                if let Err(error) = self.repaint_all() {
                    self.write_failed(error);
                }
                return;
            }
        }
        let Some(finished) = self.editor.finished() else {
            return;
        };
        // The editor drew over the screen: the queue was flushed clean before
        // launch, so enter alternate screen first and then repaint every cell.
        let entered =
            crate::console::enter(self.terminal.backend_mut()).and_then(|()| self.repaint_all());
        if let Err(error) = entered {
            // `finished` drops on return, resuming input; no held alert is
            // written to a lost terminal.
            if self.write_failed(error) {
                return;
            }
        }
        match finished.resume_input(&mut self.notifier, self.access) {
            Ok(text) => {
                self.ui.input.composer.replace(&text);
                self.ui.input.vim.settle(&mut self.ui.input.composer);
                self.ui.input.recall.edited();
                self.ui.input.pastes.prune(&keys::draft(&self.ui));
                self.ui.status = "Draft updated from the editor".into();
            }
            Err(error) => self.ui.status = error.to_string(),
        }
        self.dirty = true;
    }

    /// Paint every cell on the next frame. A resize resets the diff buffer
    /// without a cursor query, whose reply would arrive on held input.
    fn repaint_all(&mut self) -> io::Result<()> {
        self.presenter = present::Presenter::default();
        let (width, height) = crossterm::terminal::size()?;
        self.terminal
            .resize(ratatui::layout::Rect::new(0, 0, width, height))
    }

    /// Whether frames are queued that the terminal has not taken yet.
    fn output_stalled(&self) -> bool {
        self.batch.stalled()
    }

    /// A terminal that is not reading yet keeps its frame queued, and the
    /// screen is painted again a frame from now rather than spun on. Any other
    /// write failure loses the terminal. True when it was lost.
    fn write_failed(&mut self, error: impl std::fmt::Display) -> bool {
        if self.output_stalled() {
            self.last = Instant::now();
            self.dirty = true;
            return false;
        }
        let elapsed = self.input_started.elapsed();
        terminal_lost(&mut self.ui, self.backend, self.access, elapsed, error);
        true
    }

    /// While the terminal is not reading, frames wait rather than block the
    /// loop and the signals it polls. Once it takes the queue, every cell is
    /// painted again: a refused frame may have stopped part way. `Some` ends
    /// this paint with the loop's answer.
    fn hold_stalled_frames(&mut self) -> Option<bool> {
        if !self.output_stalled() {
            return None;
        }
        let drained =
            io::Write::flush(self.terminal.backend_mut()).and_then(|()| self.repaint_all());
        drained.err().map(|error| !self.write_failed(error))
    }

    fn refresh_after_input(&mut self) {
        self.dirty |= self.ui.settle_deferred_receipt();
        self.dirty |= crate::ui_ops::clipboard::poll(
            &mut self.clipboard,
            &mut self.ui,
            self.input_started.elapsed(),
        );
        self.dirty |= self
            .ui
            .transcript
            .tick_compactions(self.input_started.elapsed());
        self.dirty |= crate::ui_ops::sessions::poll_search(
            &mut self.ui,
            self.backend,
            self.input_started.elapsed(),
        );
        let mention_enabled = self.ui.mentions_enabled();
        if !self.ui.quit.closing() && self.ui.launch.readiness.attached() {
            let draft = keys::draft(&self.ui);
            if let Err(error) = crate::ui_ops::slash::request_catalog(
                &mut self.ui.input.slash,
                &draft,
                self.backend,
            ) {
                self.ui.status = error.to_string();
                self.dirty = true;
            }
        }
        self.dirty |= self
            .ui
            .input
            .mentions
            .sync(&self.ui.input.composer, mention_enabled);
        self.dirty |= self.ui.input.mentions.poll();
    }

    fn echo_input(&mut self, observed: &InputBatch, previously_dirty: bool) -> bool {
        if observed.other_input {
            self.typing_pause.cancel();
        }
        if observed.edited && !observed.other_input && !self.output_stalled() {
            // Echo before protocol work or the next transcript commit deadline.
            if let Err(error) = self.presenter.paint(
                &mut self.terminal,
                &mut self.ui,
                &mut self.capture,
                self.bytes,
                self.batch,
                true,
            ) {
                return !self.write_failed(error);
            }
            self.typing_pause.edited(tokio::time::Instant::now());
            self.dirty = previously_dirty;
        }
        true
    }

    fn advance_launch(&mut self, drained: bool) {
        if self.ui.launch.waiting_to_send() {
            if let Err(error) = self.input.probe() {
                self.ui.launch.cancel();
                self.ui.status = error.to_string();
                self.dirty = true;
            }
            if drained && self.input.drained() {
                self.dirty |= crate::ui_ops::launch::finish(&mut self.ui, self.backend);
            }
        }
        if !self.ui.launch.has_intent() {
            self.input.retire();
        }
    }

    fn advance_projection(&mut self) {
        let heartbeat = backend::heartbeat(
            self.ui.session.link,
            self.backend.updates.pass_age(),
            self.backend.updates.intake(),
        );
        self.dirty |= self.ui.session.set(|part| &mut part.heartbeat, heartbeat);
        self.dirty |= crate::ui_ops::sending::advance(&mut self.ui, self.backend);
        self.dirty |= crate::ui_ops::followups::advance(&mut self.ui, self.backend);
        self.dirty |= crate::ui_ops::clipboard::poll(
            &mut self.clipboard,
            &mut self.ui,
            self.input_started.elapsed(),
        );
        if let Err(error) = self.ui.clipboard.send_to(self.terminal.backend_mut()) {
            self.write_failed(error);
        }
        match self.ui.transcript.refresh_highlights() {
            Ok(changed) => self.dirty |= changed,
            Err(error) => {
                self.ui.status = error.to_string();
                self.dirty = true;
            }
        }
    }

    fn advance(
        &mut self,
        now: Instant,
        other_input: &mut bool,
    ) -> Option<Result<(), backend::QuitError>> {
        let binding_context = crate::ui_ops::keybindings::context(&self.ui);
        self.dirty |= self.ui.chords.expire(
            binding_context,
            now.duration_since(self.input_started),
            &self.ui.bindings,
        );
        self.dirty |= self.ui.quit.tick(now.duration_since(self.input_started));
        if let Some(exit) = self.poll_quit(now) {
            return Some(exit);
        }
        if mouse::tick(&mut self.ui, now.duration_since(self.input_started)) {
            self.dirty = true;
            *other_input = true;
        }
        self.dirty |= self
            .ui
            .workspace
            .update(|workspace| workspace.advance_mail(now.duration_since(self.input_started)));
        self.dirty |= self.ui.session.update(|session| {
            let gap = session.history.stream_gap;
            session.gap_notice.advance(gap)
        });
        self.dirty |= self.ui.activity.tick(now);
        self.dirty |= self.ui.switcher.tick(now);
        self.dirty |= self
            .ui
            .transcript
            .animate_tools(now.duration_since(self.input_started));
        self.dirty |= self
            .ui
            .transcript
            .reveal_stalled(now.duration_since(self.input_started));
        if !self.ui.running() {
            self.typing_pause.cancel();
        }
        None
    }

    fn poll_quit(&mut self, now: Instant) -> Option<Result<(), backend::QuitError>> {
        if let Some(stopped) = crate::ui_ops::quit::poll(
            &mut self.ui.quit,
            self.backend,
            now.duration_since(self.input_started),
        ) {
            if self.ui.quit.closing() {
                // The close is over whichever way it went. A timeout is returned,
                // reported once the terminal is restored, and the process exits
                // anyway: the service's own close grace covers the rare stop that
                // never acknowledged, and hanging here would be worse than a
                // bounded uncertain exit.
                return Some(stopped);
            }
            match stopped {
                Ok(()) => {
                    return Some(Ok(()));
                }
                Err(error) => {
                    self.ui.status = error.to_string();
                    self.dirty = true;
                }
            }
        }
        None
    }

    fn paint(&mut self, now: Instant, other_input: bool) -> bool {
        if !self.ui.quit.closing()
            && !self.editor.active()
            && (self.dirty || self.ui.transcript.draining())
            && self.typing_pause.remaining(now).is_zero()
            && pacing::due(now.duration_since(self.last), other_input)
        {
            if let Some(movement) = self.ui.advance_history() {
                history_request(&mut self.ui, self.backend, movement);
            }
            if let Some(proceed) = self.hold_stalled_frames() {
                return proceed;
            }
            self.ui.transcript.drain();
            if let Err(error) = self.presenter.paint(
                &mut self.terminal,
                &mut self.ui,
                &mut self.capture,
                self.bytes,
                self.batch,
                false,
            ) {
                return !self.write_failed(error);
            }
            if self.ui.permissions.permission.is_some() {
                self.ui
                    .permissions
                    .edit()
                    .permission_input
                    .presented(self.input_started.elapsed());
            }
            let requested_history = if !self.ui.views.loading() {
                if let Some(movement) = self.ui.navigation.boundary(&mut self.ui.transcript) {
                    history_request(&mut self.ui, self.backend, movement);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            self.ui.launch.painted();
            // A launch that became ready in this batch gets another input pass.
            if self.ui.launch.waiting_to_send() {
                let _ = self.wake.try_send(());
            }
            self.last = now;
            self.typing_pause.painted(now);
            self.dirty = requested_history;
        }
        true
    }

    /// The nearest deadline an idle loop must wake for with no other event:
    /// the paused mail minute, a pending chord, a session search's debounce.
    fn idle_timer(&self, now: std::time::Duration) -> Option<std::time::Duration> {
        let search = self
            .ui
            .modal
            .as_ref()
            .and_then(|modal| modal.search_wait(now));
        [
            self.ui.workspace.mail_recovery.wait(now),
            self.ui.chords.wait(now, &self.ui.bindings),
            search,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn wait_for_work(&mut self, now: Instant) {
        if self.ui.quit.closing() || self.editor.active() {
            let _ = self
                .notification
                .recv_timeout(std::time::Duration::from_millis(100));
        } else if self.dirty || self.ui.transcript.draining() {
            let remaining = FRAME_INTERVAL
                .saturating_sub(self.last.elapsed())
                .max(self.typing_pause.remaining(tokio::time::Instant::now()));
            let _ = self.notification.recv_timeout(remaining);
        } else if let Some(step) = mouse::ticking(&self.ui) {
            let _ = self.notification.recv_timeout(step);
        } else if self.refresh_connections
            || self.ui.session.stoppable()
            || self.ui.switcher.ticking()
            || self.ui.transcript.tools_running()
            || self.ui.transcript.compacting()
            || self.ui.quit.hint().is_some()
            || self.ui.clipboard.hint().is_some()
        {
            let _ = self
                .notification
                .recv_timeout(std::time::Duration::from_millis(100));
        } else if let Some(age) = self.backend.updates.pass_age() {
            // A long backend pass turns the heartbeat to lagged on time, and
            // a lagged one is re-read until the pass ends.
            let until = backend::LAG_AFTER.saturating_sub(age);
            let _ = self
                .notification
                .recv_timeout(until.max(std::time::Duration::from_millis(100)));
        } else if self.ui.session.heartbeat.starts_with("lagged") {
            let _ = self
                .notification
                .recv_timeout(std::time::Duration::from_millis(100));
        } else if let Some(remaining) = self.idle_timer(now.duration_since(self.input_started)) {
            let _ = self.notification.recv_timeout(remaining);
        } else {
            // The wake channel closing means nothing can drive this loop again.
            // That is a close like any other, so it asks for the stop instead of
            // returning past it.
            if self.notification.recv().is_err() {
                terminal_lost(
                    &mut self.ui,
                    self.backend,
                    self.access,
                    self.input_started.elapsed(),
                    "the wake channel closed",
                );
            }
        }
    }
}

/// A lost terminal is a window close, whichever path noticed it.
///
/// The HTTP connection still works when the tty is gone, so the one thing that
/// must happen is the deliberate stop: the session must not be left running
/// until its silent-loss grace expires with nobody watching it. Every terminal
/// failure funnels here rather than returning out of the loop.
fn terminal_lost(
    ui: &mut Ui,
    backend: &Backend,
    access: &crate::console::Access,
    elapsed: std::time::Duration,
    error: impl std::fmt::Display,
) {
    ui.status = format!("terminal is no longer writable: {error}");
    ui.launch.cancel();
    // The terminal is gone: restoration would only try to write to it, so the
    // close marks it unavailable before asking for the stop.
    access.close();
    crate::ui_ops::quit::close_console(&mut ui.quit, backend, elapsed);
}

/// Asks for the deliberate stop if the loop unwinds without one.
///
/// A panic skips every explicit close, so the session would keep running until
/// its silent-loss grace expired. This guard sends the same quit request on
/// drop and is disarmed by a close that already ran.
pub(super) struct PanicClose {
    quit: Option<(backend::Handoff, mpsc::SyncSender<()>)>,
}

impl PanicClose {
    pub(super) fn new(backend: &Backend) -> Self {
        Self {
            quit: Some((backend.updates.clone(), backend.wake.clone())),
        }
    }

    /// A close has been asked for (or the loop is exiting normally): the guard
    /// has nothing left to add.
    fn disarm(&mut self) {
        self.quit = None;
    }
}

impl Drop for PanicClose {
    fn drop(&mut self) {
        if let Some((handoff, wake)) = self.quit.take() {
            // Nothing will read the acknowledgement: the process is unwinding.
            // The request itself is what the service needs to stop the work.
            let (reply, _result) = mpsc::sync_channel(1);
            if handoff.request_quit(reply).is_ok() {
                let _ = wake.try_send(());
            }
        }
    }
}
