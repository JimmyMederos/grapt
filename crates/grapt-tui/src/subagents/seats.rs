//! StateEngine seats of the workspace's project, shown beside Grapt's own
//! agents in the strip and the `Alt+↓` pop-up.
use crate::backend::stateengine::{Seat, SeatActivity, StateEngineSnapshot};
use crate::ids::Agent;
use crate::transcript::{markdown::literal, palette::Palette};
use grapt_client::cells::{cells, cut};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

/// The project's seats, without the Grapt seat that is this interface's own
/// lead, which the local rows already show.
pub fn shown(snapshot: &StateEngineSnapshot, agents: &[Agent]) -> Vec<Seat> {
    let lead = super::lead_name(agents, None);
    snapshot
        .seats
        .iter()
        .filter(|seat| !(seat.provider == "grapt" && seat.name.eq_ignore_ascii_case(&lead)))
        .cloned()
        .collect()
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
    p: Palette,
) -> usize {
    for seat in live(seats) {
        let name = name(seat);
        let (glyph, glyph_color) = glyph(seat.activity, p);
        let sep_w = if col > 1 { 3 } else { 0 };
        let item_w = cells(&name) + 2;
        if col + sep_w + item_w > budget {
            break;
        }
        spans.push(Span::styled(" ".repeat(sep_w), p.normal()));
        spans.push(Span::styled(name, p.normal().fg(p.slate())));
        spans.push(Span::styled(
            format!(" {glyph}"),
            p.normal().fg(glyph_color),
        ));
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
