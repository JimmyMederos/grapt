//! Retain the last complete canvas so typing does not revisit conversation layout.
use crate::transcript::profile;
use crate::{composer, output, ui::Ui};
use crossterm::{
    execute,
    terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate},
};
use ratatui::{
    backend::Backend, buffer::Buffer, layout::Rect, Frame, Terminal, TerminalOptions, Viewport,
};
use std::{cell::Cell, io::Write};

/// Resize events own geometry after attachment; a paint needs no console RPC.
pub fn terminal<B: Backend>(backend: B) -> Result<Terminal<B>, B::Error> {
    let area = backend.size()?.into();
    let mut terminal = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Fixed(area),
        },
    )?;
    // Apache-2.0, Copyright 2025 OpenAI.
    // A fresh diff buffer cannot describe foreign text already on the screen,
    // including default-style spaces in the last row.
    terminal.backend_mut().clear()?;
    Ok(terminal)
}

#[derive(Default)]
pub struct Presenter {
    canvas: Option<Buffer>,
    composer: Rect,
    transcript_focus: bool,
    chrome: Option<Chrome>,
}

impl Presenter {
    pub fn capture_selection(&self, ui: &mut Ui) {
        if let Some(canvas) = &self.canvas {
            ui.selection.capture(canvas, ui.transcript_area);
        }
    }

    fn render(&mut self, ui: &mut Ui, frame: &mut Frame<'_>, input: bool) {
        let enabled = !ui.input_owned() && ui.pending.is_none() && ui.launch.readiness.attached();
        ui.slash.sync(
            &ui.composer.lines().join("\n"),
            ui.composer.cursor(),
            enabled,
        );
        // A seat view repaints whole: the retained canvas holds the local
        // transcript, which neither fast path below may show through it.
        if input && ui.seat_view.is_none() && self.repaint_composer(ui, frame) {
            return;
        }
        // Any overlay, the grants pane among them, takes a full paint, so
        // the canvas never keeps one after it closes.
        let clean = !ui.input_owned()
            && ui.seat_view.is_none()
            && !ui.mentions.visible()
            && !ui.slash.visible()
            && ui.switcher.focus.is_none();
        if clean
            && self
                .chrome
                .as_ref()
                .is_some_and(|chrome| chrome.matches(ui, frame.area()))
        {
            if let Some(canvas) = &self.canvas {
                copy_canvas(frame.buffer_mut(), canvas);
            }
            ui.draw_stream(frame, self.canvas.as_ref());
        } else {
            ui.draw(frame);
            self.chrome = clean.then(|| Chrome::capture(ui, frame.area()));
        }
        self.composer = ui.composer_area;
        self.transcript_focus = ui.transcript.tools_focused();
        match &mut self.canvas {
            Some(canvas) => copy_canvas(canvas, frame.buffer_mut()),
            None => self.canvas = Some(frame.buffer_mut().clone()),
        }
    }

    fn repaint_composer(&self, ui: &mut Ui, frame: &mut Frame<'_>) -> bool {
        if self.transcript_focus == ui.transcript.tools_focused()
            && self.chrome.as_ref().is_some_and(|chrome| {
                chrome.policy == ui.policy
                    && chrome.bypass_permissions == ui.bypass_permissions
                    && chrome.mail_attention == ui.mail_attention
                    && chrome.continuity_attention == ui.continuity_attention
                    && chrome.mail_recovery == ui.mail_recovery
                    && chrome.clipboard_hint.as_deref() == ui.clipboard.hint()
                    && chrome.key_chord.as_deref() == ui.chords.hint()
                    && chrome.queued == ui.queued
                    && chrome.followups == ui.followups.revision()
                    && chrome.sending == ui.sending.revision()
                    && chrome.images == ui.images.revision()
            })
            && !ui.input_owned()
            && !ui.mentions.visible()
            && !ui.slash.visible()
            && ui.switcher.focus.is_none()
        {
            if let Some(canvas) = &self.canvas {
                let (rows, cursor) = crate::forms::editor::rows(
                    &ui.composer,
                    frame.area().width.saturating_sub(4),
                    ui.palette,
                );
                let area = composer::area(
                    frame.area(),
                    rows.len() + ui.images.len(),
                    crate::recovery::rows(
                        ui,
                        usize::from(crate::chrome::inner(frame.area()).width),
                    )
                    .len()
                        + usize::from(ui.policy_banner().is_some()),
                    ui.switcher.height(
                        &ui.agents,
                        &crate::subagents::seats::shown(&ui.stateengine),
                        frame.area().height,
                    ),
                    ui.activity.active(),
                    crate::chrome::footer_height(ui, frame.area().width),
                );
                if canvas.area == frame.area() && area == self.composer {
                    copy_canvas(frame.buffer_mut(), canvas);
                    let active_agent = crate::chrome::active_agent_name(ui);
                    let helper_of =
                        crate::subagents::viewing_helper(&ui.agents, active_agent.as_deref());
                    composer::paint(
                        frame,
                        area,
                        rows,
                        cursor,
                        ui.palette,
                        composer::Labels {
                            mode: ui.vim_label(),
                            empty: crate::ui::draft(ui).is_empty(),
                            agent: active_agent.as_deref(),
                            helper_of: helper_of.as_ref().map(|(h, l)| (h.as_str(), l.as_str())),
                            seat: ui
                                .seat_view
                                .as_ref()
                                .map(|view| (view.name.as_str(), view.provider.as_str())),
                            has_folded_paste: ui.pastes.has_chips(&crate::ui::draft(ui)),
                            running: ui.running(),
                            bypass: ui.bypass_permissions,
                            mentions: ui.mentions.inserted(),
                        },
                        &mut ui.images,
                    );
                    return true;
                }
            }
        }
        false
    }

    pub fn paint<B: Backend + Write>(
        &mut self,
        terminal: &mut Terminal<B>,
        ui: &mut Ui,
        capture: &mut profile::Capture,
        bytes: &Cell<u64>,
        batch: &output::Batch,
        input: bool,
    ) -> Result<(), PaintError<B::Error>> {
        let started = capture.begin();
        bytes.set(0);
        let frame = batch.begin();
        execute!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
        let drawn = terminal
            .draw(|frame| {
                self.render(ui, frame, input);
                ui.selection
                    .paint(frame.buffer_mut(), ui.transcript_area, ui.palette);
            })
            .map(|_| ());
        let ended = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
        drop(frame);
        let flushed = Write::flush(terminal.backend_mut());
        drawn.map_err(PaintError::Draw)?;
        ended?;
        flushed?;
        capture
            .record(started, bytes.get())
            .map_err(PaintError::Profile)
    }
}

/// Why a frame did not reach the terminal.
#[derive(Debug, thiserror::Error)]
pub enum PaintError<E> {
    #[error("{0}")]
    Write(#[from] std::io::Error),
    #[error("{0}")]
    Draw(#[source] E),
    #[error("{0}")]
    Profile(#[source] std::io::Error),
}

// Only presentation metadata is retained; protocol state keeps its existing owner.

struct Chrome {
    area: Rect,
    footer_height: u16,
    images: u64,
    palette: crate::transcript::palette::Palette,
    agents: Vec<crate::backend::Agent>,
    model: Option<grapt_client::wire::ModelRow>,
    title: String,
    status: String,
    command_notice: Option<String>,
    clipboard_hint: Option<String>,
    key_chord: Option<String>,
    policy: Option<String>,
    bypass_permissions: bool,
    queued: grapt_client::wire::QueuedInputPreview,
    followups: u64,
    sending: u64,
    mail_attention: Option<grapt_api::wire::MailAttentionInfo>,
    continuity_attention: Option<grapt_api::wire::ContinuityAttentionInfo>,
    mail_recovery: crate::mail_status::Recovery,
    usage: grapt_client::view::status::Snapshot,
    feedback: Option<grapt_client::projection::feedback::Feedback>,
    composer: Vec<String>,
    cursor: ratatui_textarea::DataCursor,
    /// A mode change can leave the draft and cursor exactly as they were.
    vim_label: Option<&'static str>,
    loading: bool,
    execution: ExecutionChrome,
    browsing: bool,
    empty_transcript: bool,
    zero_connections: bool,
    directory: Option<String>,
    switcher: (Option<usize>, Option<usize>, usize, u64),
}
struct ExecutionChrome {
    running: bool,
    active: bool,
}

impl Chrome {
    fn capture(ui: &Ui, area: Rect) -> Self {
        Self {
            area,
            footer_height: crate::chrome::footer_height(ui, area.width),
            images: ui.images.revision(),
            palette: ui.palette,
            agents: ui.agents.clone(),
            model: ui.model.clone(),
            title: ui.title.clone(),
            status: ui.status.clone(),
            command_notice: ui.command_notice.clone(),
            clipboard_hint: ui.clipboard.hint().map(str::to_owned),
            key_chord: ui.chords.hint().map(str::to_owned),
            policy: ui.policy.clone(),
            bypass_permissions: ui.bypass_permissions,
            queued: ui.queued.clone(),
            followups: ui.followups.revision(),
            sending: ui.sending.revision(),
            mail_attention: ui.mail_attention,
            continuity_attention: ui.continuity_attention,
            mail_recovery: ui.mail_recovery.clone(),
            usage: ui.usage.clone(),
            feedback: ui.feedback.clone(),
            composer: ui.composer.lines().to_vec(),
            cursor: ui.composer.cursor(),
            vim_label: ui.vim_label(),
            loading: ui.navigation.loading(),
            execution: ExecutionChrome {
                running: ui.running(),
                active: ui.activity.active(),
            },
            browsing: ui.history.browsing,
            empty_transcript: ui.transcript.is_empty(),
            zero_connections: ui.connect.zero_connections(),
            directory: ui.directory.clone(),
            switcher: ui.switcher.view(),
        }
    }
    fn matches(&self, ui: &Ui, area: Rect) -> bool {
        self.area == area
            && self.footer_height == crate::chrome::footer_height(ui, area.width)
            && self.images == ui.images.revision()
            && self.palette == ui.palette
            && self.agents == ui.agents
            && self.model == ui.model
            && self.title == ui.title
            && self.status == ui.status
            && self.command_notice == ui.command_notice
            && self.clipboard_hint.as_deref() == ui.clipboard.hint()
            && self.key_chord.as_deref() == ui.chords.hint()
            && self.policy == ui.policy
            && self.bypass_permissions == ui.bypass_permissions
            && self.queued == ui.queued
            && self.followups == ui.followups.revision()
            && self.sending == ui.sending.revision()
            && self.mail_attention == ui.mail_attention
            && self.continuity_attention == ui.continuity_attention
            && self.mail_recovery == ui.mail_recovery
            && self.usage == ui.usage
            && self.feedback == ui.feedback
            && self.composer == ui.composer.lines()
            && self.cursor == ui.composer.cursor()
            && self.vim_label == ui.vim_label()
            && self.loading == ui.navigation.loading()
            && self.execution.running == ui.running()
            && self.execution.active == ui.activity.active()
            && self.browsing == ui.history.browsing
            && self.empty_transcript == ui.transcript.is_empty()
            && self.zero_connections == ui.connect.zero_connections()
            && self.directory == ui.directory
            && self.switcher == ui.switcher.view()
    }
}

#[cfg(test)]
mod canvas_tests;
#[cfg(all(test, not(windows)))]
mod flush_tests;
#[cfg(test)]
mod geometry_tests;
#[cfg(test)]
mod tests;

// Buffer derives Clone, whose default clone_from replaces its complete Vec.
// Reuse cell storage after the terminal dimensions have settled.
fn copy_canvas(target: &mut Buffer, source: &Buffer) {
    target.area = source.area;
    target.content.clone_from(&source.content);
}
