//! StateEngine seats of the workspace's project, shown beside Grapt's own
//! agents in the strip and the Agents hub.
use crate::backend::stateengine::{Seat, SeatActivity, StateEngineSnapshot};
use crate::transcript::{markdown::literal, palette::Palette};
use grapt_client::cells::cells;
use ratatui::{
    style::{Color, Modifier},
    text::Span,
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

impl super::Switcher {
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
