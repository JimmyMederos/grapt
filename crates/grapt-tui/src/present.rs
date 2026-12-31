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
use std::{borrow::Cow, cell::Cell, io::Write};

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
    chrome: Option<Chrome<'static>>,
    /// The rects the last stream frame wrote, kept for its allocation.
    damage: Vec<Rect>,
}

impl Presenter {
    pub fn capture_selection(&self, ui: &mut Ui) {
        if let Some(canvas) = &self.canvas {
            ui.selection.capture(canvas, ui.layout.transcript_area);
        }
    }

    fn render(&mut self, ui: &mut Ui, frame: &mut Frame<'_>, input: bool) {
        let enabled =
            !ui.input_owned() && ui.input.pending.is_none() && ui.launch.readiness.attached();
        ui.input.sync_slash(enabled);
        // A seat view repaints whole: the retained canvas holds the local
        // transcript, which neither fast path below may show through it.
        if input && ui.workspace.seat_view.is_none() && self.repaint_composer(ui, frame) {
            ui.palette.ground(frame.buffer_mut());
            return;
        }
        // Any overlay, the grants pane among them, takes a full paint, so
        // the canvas never keeps one after it closes.
        let clean = !ui.input_owned() && ui.workspace.seat_view.is_none() && !ui.input.suggesting();
        let streamed = clean
            && self
                .chrome
                .as_ref()
                .is_some_and(|chrome| chrome.matches(ui, frame.area()));
        if streamed {
            if let Some(canvas) = &self.canvas {
                copy_canvas(frame.buffer_mut(), canvas);
            }
            ui.draw_stream(frame, self.canvas.as_ref(), &mut self.damage);
        } else {
            ui.draw(frame);
            self.chrome = clean.then(|| Chrome::capture(ui, frame.area()).into_owned());
        }
        self.composer = ui.layout.composer_area;
        self.transcript_focus = ui.transcript.tools_focused();
        match &mut self.canvas {
            Some(canvas) if streamed && canvas.area == frame.area() => {
                copy_damage(canvas, frame.buffer_mut(), &self.damage);
                debug_assert!(canvas == frame.buffer_mut(), "a stream write went unnamed");
            }
            Some(canvas) => copy_canvas(canvas, frame.buffer_mut()),
            None => self.canvas = Some(frame.buffer_mut().clone()),
        }
    }

    fn repaint_composer(&self, ui: &mut Ui, frame: &mut Frame<'_>) -> bool {
        if self.transcript_focus == ui.transcript.tools_focused()
            && self
                .chrome
                .as_ref()
                .is_some_and(|chrome| chrome.surround == Surround::of(ui))
            && !ui.input_owned()
            && !ui.input.suggesting()
        {
            if let Some(canvas) = &self.canvas {
                let (rows, cursor) = crate::forms::editor::rows(
                    &ui.input.composer,
                    frame.area().width.saturating_sub(4),
                    ui.palette,
                );
                let area = composer::area(
                    frame.area(),
                    rows.len() + ui.input.images.len(),
                    crate::ui::recovery::rows(
                        ui,
                        usize::from(crate::ui::chrome::inner(frame.area()).width),
                    )
                    .len()
                        + usize::from(ui.permissions.policy_banner().is_some()),
                    ui.switcher.height(
                        &ui.session.agents,
                        &crate::subagents::seats::shown(&ui.workspace.stateengine),
                        frame.area().height,
                    ),
                    ui.activity.active(),
                    crate::ui::chrome::footer_height(ui, frame.area().width),
                );
                if canvas.area == frame.area() && area == self.composer {
                    copy_canvas(frame.buffer_mut(), canvas);
                    let active_agent = ui.session.active_agent_name();
                    let helper_of = crate::subagents::viewing_helper(
                        &ui.session.agents,
                        active_agent.as_deref(),
                    );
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
                                .workspace
                                .seat_view
                                .as_ref()
                                .map(|view| (view.name.as_str(), view.provider.as_str())),
                            has_folded_paste: ui.input.pastes.has_chips(&crate::ui::draft(ui)),
                            running: ui.running(),
                            bypass: ui.permissions.bypass_permissions,
                            mentions: ui.input.mentions.inserted(),
                        },
                        &mut ui.input.images,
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
                ui.selection.paint(
                    frame.buffer_mut(),
                    ui.layout.transcript_area,
                    &ui.transcript,
                    ui.palette,
                );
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

/// What the composer fast path paints around: a change to any of it moves
/// rows the composer does not own. Tracked parts stand in by revision.
#[derive(PartialEq)]
struct Surround<'a> {
    session: u64,
    workspace: u64,
    permissions: u64,
    clipboard_hint: Option<Cow<'a, str>>,
    key_chord: Option<Cow<'a, str>>,
    images: u64,
    followups: u64,
    sending: u64,
    /// How many questions wait, and where the row that says so was painted.
    questions: (usize, Rect),
}

impl<'a> Surround<'a> {
    fn of(ui: &'a Ui) -> Self {
        Self {
            session: ui.session.revision(),
            workspace: ui.workspace.revision(),
            permissions: ui.permissions.revision(),
            clipboard_hint: ui.clipboard.hint().map(Cow::Borrowed),
            key_chord: ui.chords.hint().map(Cow::Borrowed),
            images: ui.input.images.revision(),
            followups: ui.input.followups.revision(),
            sending: ui.input.sending.revision(),
            questions: ui.forms.waiting_row(),
        }
    }

    fn into_owned(self) -> Surround<'static> {
        let owned = |text: Cow<'a, str>| Cow::Owned(text.into_owned());
        Surround {
            session: self.session,
            workspace: self.workspace,
            permissions: self.permissions,
            clipboard_hint: self.clipboard_hint.map(owned),
            key_chord: self.key_chord.map(owned),
            images: self.images,
            followups: self.followups,
            sending: self.sending,
            questions: self.questions,
        }
    }
}

/// What the retained canvas was painted from. Equality is derived, so the
/// idle check is "would a capture now differ", never a hand-kept mirror; the
/// tracked parts make every field they gain part of it. A capture borrows the
/// text it covers; only the one kept for later frames owns a copy.
#[derive(PartialEq)]
struct Chrome<'a> {
    surround: Surround<'a>,
    area: Rect,
    footer_height: u16,
    palette: crate::transcript::palette::Palette,
    notices: u64,
    usage: u64,
    status: Cow<'a, str>,
    composer: Cow<'a, [String]>,
    cursor: ratatui_textarea::DataCursor,
    selection: Option<((usize, usize), (usize, usize))>,
    /// A mode change can leave the draft and cursor exactly as they were.
    vim_label: Option<&'static str>,
    loading: bool,
    active: bool,
    empty_transcript: bool,
    live_compaction: Option<std::time::Duration>,
    zero_connections: bool,
    switcher: u64,
}

impl<'a> Chrome<'a> {
    fn capture(ui: &'a Ui, area: Rect) -> Self {
        Self {
            surround: Surround::of(ui),
            area,
            footer_height: crate::ui::chrome::footer_height(ui, area.width),
            palette: ui.palette,
            notices: ui.notices.revision(),
            usage: ui.usage.revision(),
            status: Cow::Borrowed(&ui.status),
            composer: Cow::Borrowed(ui.input.composer.lines()),
            cursor: ui.input.composer.cursor(),
            selection: ui.input.composer.selection_range(),
            vim_label: ui.vim_label(),
            loading: ui.navigation.loading(),
            active: ui.activity.active(),
            empty_transcript: ui.transcript.is_empty(),
            live_compaction: ui.transcript.live_compaction(),
            zero_connections: ui.connect.zero_connections(),
            switcher: ui.switcher.view(),
        }
    }

    fn matches(&self, ui: &Ui, area: Rect) -> bool {
        *self == Chrome::capture(ui, area)
    }

    fn into_owned(self) -> Chrome<'static> {
        Chrome {
            surround: self.surround.into_owned(),
            area: self.area,
            footer_height: self.footer_height,
            palette: self.palette,
            notices: self.notices,
            usage: self.usage,
            status: Cow::Owned(self.status.into_owned()),
            composer: Cow::Owned(self.composer.into_owned()),
            cursor: self.cursor,
            selection: self.selection,
            vim_label: self.vim_label,
            loading: self.loading,
            active: self.active,
            empty_transcript: self.empty_transcript,
            live_compaction: self.live_compaction,
            zero_connections: self.zero_connections,
            switcher: self.switcher,
        }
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

/// Copy only the named rects between two canvases of one area.
fn copy_damage(target: &mut Buffer, source: &Buffer, damage: &[Rect]) {
    for rect in damage {
        let rect = rect.intersection(source.area);
        if rect.is_empty() {
            continue;
        }
        for y in rect.top()..rect.bottom() {
            let start = source.index_of(rect.x, y);
            let row = start..start + usize::from(rect.width);
            target.content[row.clone()].clone_from_slice(&source.content[row]);
        }
    }
}
