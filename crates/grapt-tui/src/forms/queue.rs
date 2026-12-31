//! Questions the assistant did not wait for: one row above the composer says
//! how many are open, and the card opens only when the user asks for it.
use crate::{
    forms::{draft::Draft, is_ask, Board},
    transcript::palette::Palette,
};
use grapt_client::{
    cells::cut,
    wire::{FormRow, FormState},
};
use ratatui::{
    layout::{Position, Rect},
    text::{Line, Span},
    Frame,
};

/// Whether the assistant goes on without the answer to `row`.
pub(crate) fn unattended(row: &FormRow) -> bool {
    is_ask(row)
        && row
            .metadata
            .get("delivery")
            .and_then(serde_json::Value::as_str)
            == Some("async")
}

fn open(draft: &Draft) -> bool {
    draft.listed && draft.state.as_ref().is_none_or(FormState::is_open)
}

impl Board {
    fn shows_unattended(&self) -> bool {
        let shown = self.drafts.get(self.selected);
        shown.is_some_and(|draft| unattended(&draft.row))
    }

    /// Whether the assistant waits for the question the card shows.
    pub fn holds_turn(&self) -> bool {
        self.input_band() && !self.shows_unattended()
    }

    /// How many questions wait behind the row.
    pub fn waiting(&self) -> usize {
        if self.input_band() {
            return 0;
        }
        let waits = |draft: &&Draft| open(draft) && unattended(&draft.row);
        self.drafts.iter().filter(waits).count()
    }

    /// Show the question that holds the turn, else the selected one, else the
    /// first one still open.
    pub fn open(&mut self) {
        self.unpainted();
        if self.show_held() {
            return;
        }
        if !self.drafts.get(self.selected).is_some_and(open) {
            self.selected = self.drafts.iter().position(open).unwrap_or(self.selected);
        }
        self.focused = !self.drafts.is_empty();
    }

    /// Put the question back behind the row, its answers so far kept. One that
    /// holds the turn, and arrived while the card was open, takes its place.
    pub(super) fn later(&mut self) {
        self.unpainted();
        if let Some(draft) = self.drafts.get_mut(self.selected) {
            draft.save();
        }
        self.focused = false;
        self.show_held();
    }

    /// The question on the card is over. A keypress meant for it must not reach
    /// another, except one that holds the turn and has not been shown.
    pub(super) fn release(&mut self) {
        self.focused = false;
        self.show_held();
    }

    /// Show the first undecided question the assistant waits for, if any.
    fn show_held(&mut self) -> bool {
        let held =
            |draft: &Draft| open(draft) && draft.decision.is_none() && !unattended(&draft.row);
        let Some(next) = self.drafts.iter().position(held) else {
            return false;
        };
        self.selected = next;
        self.focused = true;
        true
    }

    /// What the row says, and where the last frame painted it. It is nowhere
    /// once the questions change, so the next frame paints it again.
    pub fn waiting_row(&self) -> (usize, Rect) {
        (self.waiting(), self.row)
    }

    /// Whether `point` is on the row, where the last frame painted it.
    pub fn row_at(&self, point: Position) -> bool {
        self.row.contains(point)
    }

    /// The frame has no row.
    pub fn hide_row(&mut self) {
        self.row = Rect::default();
    }

    pub fn draw_row(&mut self, frame: &mut Frame<'_>, area: Rect, shortcut: &str, p: Palette) {
        let count = self.waiting();
        let plural = if count == 1 { "" } else { "s" };
        let text = format!("{count} question{plural} waiting — click or {shortcut} to answer");
        let room = usize::from(area.width.saturating_sub(2));
        let line = Line::from(vec![
            Span::styled("? ", p.normal().fg(p.accent)),
            Span::styled(cut(&text, room).to_string(), p.normal().fg(p.text)),
        ]);
        frame.render_widget(line, area);
        self.row = area;
    }
}
