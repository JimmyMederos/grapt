//! A StateEngine seat's conversation in Grapt's own transcript styling,
//! read from StateEngine's history: no terminal of the seat is embedded.
//! Messages typed while viewing go to the seat; `esc` returns to the lead.
use crate::backend::stateengine::{
    Role, Seat, SeatEntry, SeatTranscript, SendNotice, StateEngineRequest, StateEngineSnapshot,
    ToolOutcome,
};
use crate::backend::{send, Backend, Command};
use crate::transcript::{
    markdown::{literal, wrap, Incremental, Markdown},
    palette::Palette,
};
use crate::ui::Ui;
use grapt_client::cells::{cells, cut};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Clear, Paragraph, Widget},
    Frame,
};

/// The seat being viewed and how far its transcript is scrolled.
pub struct SeatView {
    pub project_id: String,
    pub agent_id: String,
    pub name: String,
    pub provider: String,
    /// Rows scrolled up from the newest; 0 follows new history.
    from_bottom: usize,
    renderer: Markdown,
}

impl SeatView {
    fn new(project_id: String, seat: &Seat) -> Self {
        Self {
            project_id,
            agent_id: seat.id.clone(),
            name: literal(&seat.name).replace('\n', " "),
            provider: literal(&seat.provider).replace('\n', " "),
            from_bottom: 0,
            renderer: Markdown::new(),
        }
    }

    /// Scroll by `rows`; positive moves toward older history, as
    /// [`crate::navigation`] counts transcript scrolling.
    pub fn scroll(&mut self, rows: i64) {
        let step = usize::try_from(rows.unsigned_abs()).unwrap_or(usize::MAX);
        self.from_bottom = if rows >= 0 {
            self.from_bottom.saturating_add(step)
        } else {
            self.from_bottom.saturating_sub(step)
        };
    }

    /// The history the bridge read for this seat, if it has answered yet.
    fn transcript<'a>(&self, snapshot: &'a StateEngineSnapshot) -> Option<&'a SeatTranscript> {
        snapshot
            .seat_view
            .as_ref()
            .filter(|seen| seen.project_id == self.project_id && seen.agent_id == self.agent_id)
    }

    /// Paint the transcript into `area`, newest at the bottom.
    pub fn paint(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        snapshot: &StateEngineSnapshot,
        p: Palette,
    ) {
        frame.render_widget(Clear, area);
        let rows = self.rows(snapshot, area.width, p);
        let height = usize::from(area.height);
        let longest = rows.len().saturating_sub(height);
        self.from_bottom = self.from_bottom.min(longest);
        let start = longest - self.from_bottom;
        let shown: Vec<Line<'static>> = rows.into_iter().skip(start).take(height).collect();
        Paragraph::new(shown)
            .style(p.normal())
            .render(area, frame.buffer_mut());
    }

    fn rows(&self, snapshot: &StateEngineSnapshot, width: u16, p: Palette) -> Vec<Line<'static>> {
        let Some(transcript) = self.transcript(snapshot) else {
            return vec![Line::styled(
                format!("Reading {}'s history…", self.name),
                p.normal().fg(p.muted),
            )];
        };
        let mut rows = Vec::new();
        if transcript.entries.is_empty() && transcript.error.is_none() {
            rows.push(Line::styled(
                format!("{} has no recorded turns yet", self.name),
                p.normal().fg(p.muted),
            ));
        }
        for entry in &transcript.entries {
            if !rows.is_empty() {
                rows.push(Line::default());
            }
            rows.extend(self.entry(entry, width, p));
        }
        if let Some(error) = &transcript.error {
            rows.push(Line::default());
            rows.push(Line::styled(
                format!("History unavailable: {}", literal(error)),
                p.normal().fg(p.bad),
            ));
        }
        match &transcript.notice {
            Some(SendNotice::Sent) => rows.push(Line::styled(
                format!("Sent to {}", self.name),
                p.normal().fg(p.faint()),
            )),
            Some(SendNotice::Refused(reason)) => rows.push(Line::styled(
                format!("Message not sent: {}", literal(reason)),
                p.normal().fg(p.bad),
            )),
            None => {}
        }
        rows
    }

    fn entry(&self, entry: &SeatEntry, width: u16, p: Palette) -> Vec<Line<'static>> {
        match entry {
            SeatEntry::Turn {
                role: Role::Assistant,
                text,
            } => self.markdown(text, width, p),
            SeatEntry::Turn {
                role: Role::User,
                text,
            } => rail(text, width, p),
            SeatEntry::Message {
                owner: true, text, ..
            } => rail(text, width, p),
            SeatEntry::Message { from, text, .. } => {
                let mut rows = vec![Line::styled(
                    format!("from {}", literal(from)),
                    p.normal().fg(p.slate()),
                )];
                rows.extend(self.markdown(text, width, p));
                rows
            }
            SeatEntry::Tool { name, outcome } => {
                let colour = match outcome {
                    ToolOutcome::Running => p.accent,
                    ToolOutcome::Succeeded => p.good,
                    ToolOutcome::Failed => p.bad,
                    ToolOutcome::Other => p.faint(),
                };
                let name = cut(&literal(name), usize::from(width.saturating_sub(2)));
                vec![Line::from(vec![
                    Span::styled("● ", p.normal().fg(colour)),
                    Span::styled(name, p.normal().fg(p.text).add_modifier(Modifier::BOLD)),
                ])]
            }
            SeatEntry::System(text) => vec![Line::styled(text.clone(), p.normal().fg(p.faint()))],
        }
    }

    fn markdown(&self, text: &str, width: u16, p: Palette) -> Vec<Line<'static>> {
        let mut rows = vec![Line::default()];
        Incremental::default().append(&self.renderer, text, width.max(1), p, &mut rows);
        rows.remove(0);
        rows
    }
}

/// The user's own words behind the pink rail.
fn rail(text: &str, width: u16, p: Palette) -> Vec<Line<'static>> {
    let inner = width.saturating_sub(2).max(1);
    let lines: Vec<Line<'static>> = literal(text)
        .split('\n')
        .map(|line| Line::styled(line.to_owned(), p.normal().fg(p.text)))
        .collect();
    wrap(lines, inner)
        .into_iter()
        .map(|line| {
            let mut spans = vec![Span::styled("▎ ", p.normal().fg(p.accent))];
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect()
}

/// Open `seat`'s conversation in place of the local one.
pub fn open(ui: &mut Ui, backend: &Backend, seat: &Seat) {
    let Some(project) = ui.stateengine.active_project.as_ref() else {
        return;
    };
    let view = SeatView::new(project.id.clone(), seat);
    let request = StateEngineRequest::ViewSeat {
        project_id: view.project_id.clone(),
        agent_id: view.agent_id.clone(),
    };
    ui.switcher.close();
    match send(backend, Command::StateEngine(request)) {
        Ok(()) => {
            ui.switcher.viewing_seat = Some(view.agent_id.clone());
            ui.seat_view = Some(view);
        }
        Err(error) => ui.status = error.to_string(),
    }
}

/// Return to the local conversation; `true` when a seat was being viewed.
pub fn close(ui: &mut Ui, backend: &Backend) -> bool {
    ui.switcher.viewing_seat = None;
    if ui.seat_view.take().is_none() {
        return false;
    }
    if let Err(error) = send(
        backend,
        Command::StateEngine(StateEngineRequest::CloseSeatView),
    ) {
        ui.status = error.to_string();
    }
    true
}

/// Send a submitted draft to the viewed seat. Empty drafts stay put.
pub fn submit(ui: &mut Ui, backend: &Backend, text: &str) {
    let Some(view) = &ui.seat_view else {
        return;
    };
    if text.trim().is_empty() {
        return;
    }
    if text.len() > grapt_cli::stateengine_runtime::INPUT_BYTES {
        ui.status = format!(
            "A message to a seat is limited to {} KiB",
            grapt_cli::stateengine_runtime::INPUT_BYTES / 1024
        );
        return;
    }
    let request = StateEngineRequest::SendSeatMessage {
        project_id: view.project_id.clone(),
        agent_id: view.agent_id.clone(),
        text: text.to_owned(),
    };
    let name = view.name.clone();
    match send(backend, Command::StateEngine(request)) {
        Ok(()) => {
            ui.replace_draft_if_unchanged(text, "");
            ui.status = format!("Sending to {name}…");
        }
        Err(error) => ui.status = error.to_string(),
    }
}

impl super::Switcher {
    /// The pinned bar above a seat's transcript, the way a helper's is shown.
    pub fn draw_seat_header(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        view: &SeatView,
        lead: &str,
        p: Palette,
    ) {
        self.back = area;
        if area.is_empty() {
            return;
        }
        Clear.render(area, buf);
        let bg = p.normal().bg(p.panel);
        let right = format!("esc back to {lead} ");
        let width = usize::from(area.width);
        let room = width.saturating_sub(cells(&right) + 1);
        let name = cut(&view.name, room.saturating_sub(9));
        let provider = cut(
            &format!(" ({})", view.provider),
            room.saturating_sub(9 + cells(&name)),
        );
        let used = 9 + cells(&name) + cells(&provider);
        let mut spans = vec![
            Span::styled(" Viewing ", bg.fg(p.muted)),
            Span::styled(name, bg.fg(p.text).add_modifier(Modifier::BOLD)),
            Span::styled(provider, bg.fg(p.muted)),
            Span::styled(" ".repeat(width.saturating_sub(used + cells(&right))), bg),
        ];
        if width >= used + cells(&right) {
            spans.push(Span::styled(right, bg.fg(p.faint())));
        }
        Paragraph::new(Line::from(spans))
            .style(bg)
            .render(area, buf);
    }
}
