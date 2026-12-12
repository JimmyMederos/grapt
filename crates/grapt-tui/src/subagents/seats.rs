//! StateEngine seats of the workspace's project, shown beside Grapt's own
//! agents in the strip and the `Alt+↓` pop-up.
use crate::backend::stateengine::{Seat, SeatActivity, StateEngineSnapshot};
use crate::transcript::{markdown::literal, palette::Palette};
use grapt_client::cells::{cells, cut};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

/// The project's seats, except the one this interface itself runs as: the
/// local rows already show it, and it never offers to stop itself. Seats are
/// told apart by StateEngine id only; a shared display name proves nothing.
pub fn shown(snapshot: &StateEngineSnapshot) -> Vec<Seat> {
    snapshot
        .seats
        .iter()
        .filter(|seat| snapshot.own_seat.as_deref() != Some(seat.id.as_str()))
        .cloned()
        .collect()
}

/// A seat stop pressed once: the exact project and seat a second press stops.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmedStop {
    pub project_id: String,
    pub seat_id: String,
}

impl super::Switcher {
    /// Keep the pop-up focus on the seat it was on when StateEngine's list
    /// changes underneath it: a refresh that adds, drops or reorders seats
    /// never moves a key onto another seat. When the focused seat is gone the
    /// focus stays in range and any armed stop is cancelled.
    pub fn sync_seats(&mut self, family_len: usize, seats: &[Seat]) {
        self.seat_ids = seats.iter().map(|seat| seat.id.clone()).collect();
        let Some(focus) = self.focus else {
            self.seat_focus = None;
            self.armed = None;
            return;
        };
        let pinned = self
            .seat_focus
            .as_ref()
            .and_then(|id| self.seat_ids.iter().position(|next| next == id));
        let rows = family_len + self.seat_ids.len();
        match pinned {
            Some(position) => self.focus = Some(family_len + position),
            None => self.focus_row(family_len, focus.min(rows.saturating_sub(1))),
        }
    }

    /// Move the pop-up focus to `index`, pinning the seat there if it is one.
    /// Landing anywhere else cancels an armed stop.
    pub fn focus_row(&mut self, family_len: usize, index: usize) {
        self.focus = Some(index);
        self.seat_focus = index
            .checked_sub(family_len)
            .and_then(|seat| self.seat_ids.get(seat))
            .cloned();
        if self
            .armed
            .as_ref()
            .is_some_and(|armed| Some(&armed.seat_id) != self.seat_focus.as_ref())
        {
            self.armed = None;
        }
    }

    /// Append the strip's seats after column `col`, the viewed one current.
    pub fn strip_seats(
        &self,
        spans: &mut Vec<Span<'static>>,
        col: usize,
        budget: usize,
        seats: &[Seat],
        p: Palette,
    ) -> usize {
        strip_items(spans, col, budget, seats, self.viewing_seat.as_deref(), p)
    }

    pub fn armed(&self) -> Option<&ArmedStop> {
        self.armed.as_ref()
    }

    pub fn arm(&mut self, stop: ArmedStop) {
        self.armed = Some(stop);
    }

    /// Cancel an armed stop; `true` when one was armed.
    pub fn disarm(&mut self) -> bool {
        self.armed.take().is_some()
    }

    /// Close the pop-up, forgetting its pinned seat and any armed stop.
    pub fn close(&mut self) {
        self.focus = None;
        self.seat_focus = None;
        self.armed = None;
    }
}

/// The pop-up's hint while a stop waits for its confirming press.
pub fn confirm_hint(armed: Option<&ArmedStop>, seats: &[Seat]) -> Option<String> {
    let armed = armed?;
    let seat = seats.iter().find(|seat| seat.id == armed.seat_id)?;
    Some(format!(
        " Stop {}? x again to confirm · esc cancel",
        name(seat)
    ))
}

/// Seats worth a place on the strip: those holding a live session.
pub fn live(seats: &[Seat]) -> impl Iterator<Item = &Seat> {
    seats.iter().filter(|seat| seat.activity.live())
}

/// Append live seats to the strip after column `col`, within `budget`
/// cells; returns the column after the last one placed.
pub fn strip_items(
    spans: &mut Vec<Span<'static>>,
    mut col: usize,
    budget: usize,
    seats: &[Seat],
    current: Option<&str>,
    p: Palette,
) -> usize {
    let shown = seats
        .iter()
        .filter(|seat| seat.activity.live() || current == Some(seat.id.as_str()));
    for seat in shown {
        let name = name(seat);
        let sep_w = if col > 1 { 3 } else { 0 };
        let item_w = cells(&name) + 2;
        if col + sep_w + item_w > budget {
            break;
        }
        spans.push(Span::styled(" ".repeat(sep_w), p.normal()));
        if current == Some(seat.id.as_str()) {
            // The viewed seat reads as current: pink marker, bold name.
            spans.push(Span::styled("› ", p.normal().fg(p.accent)));
            spans.push(Span::styled(
                name,
                p.normal().fg(p.text).add_modifier(Modifier::BOLD),
            ));
        } else {
            let (glyph, glyph_color) = glyph(seat.activity, p);
            spans.push(Span::styled(name, p.normal().fg(p.slate())));
            spans.push(Span::styled(
                format!(" {glyph}"),
                p.normal().fg(glyph_color),
            ));
        }
        col += sep_w + item_w;
    }
    col
}

pub fn name(seat: &Seat) -> String {
    literal(&seat.name).replace('\n', " ")
}

pub fn glyph(activity: SeatActivity, p: Palette) -> (&'static str, Color) {
    match activity {
        SeatActivity::Working | SeatActivity::Starting => ("●", p.accent),
        SeatActivity::Idle => ("✓", p.good),
        SeatActivity::Attention => ("✗", p.bad),
        SeatActivity::Stopping | SeatActivity::Stopped | SeatActivity::Unknown => ("●", p.faint()),
    }
}

/// `claude · claude-opus-5-5`, or the harness alone without a model.
fn harness(seat: &Seat) -> String {
    let provider = literal(&seat.provider);
    match seat.model.as_deref() {
        Some(model) => format!("{provider} · {}", literal(model)),
        None => provider,
    }
    .replace('\n', " ")
}

/// One seat row of the pop-up: marker, glyph, name, harness and activity.
pub fn popup_row(
    buf: &mut Buffer,
    area: Rect,
    seat: &Seat,
    name_col: usize,
    selected: bool,
    p: Palette,
) {
    let bg = if selected {
        p.normal().bg(p.selection())
    } else {
        p.normal().bg(p.panel)
    };
    let (glyph, color) = glyph(seat.activity, p);
    let width = usize::from(area.width);
    let activity = format!("{} ", seat.activity.label());
    let name = cut(&name(seat), name_col);
    let pad = name_col.saturating_sub(cells(&name)) + 2;
    let room = width.saturating_sub(4 + name_col + 2 + cells(&activity));
    let detail = cut(&harness(seat), room);
    let gap = room.saturating_sub(cells(&detail));
    let spans = vec![
        Span::styled(if selected { "› " } else { "  " }, bg.fg(p.accent)),
        Span::styled(format!("{glyph} "), bg.fg(color)),
        Span::styled(
            name,
            if selected {
                bg.fg(p.slate()).add_modifier(Modifier::BOLD)
            } else {
                bg.fg(p.slate())
            },
        ),
        Span::styled(" ".repeat(pad), bg),
        Span::styled(detail, bg.fg(p.faint())),
        Span::styled(" ".repeat(gap), bg),
        Span::styled(activity, bg.fg(p.muted)),
    ];
    Paragraph::new(Line::from(spans))
        .style(bg)
        .render(area, buf);
}
