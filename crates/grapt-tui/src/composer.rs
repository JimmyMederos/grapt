//! The editor owns text/history. Presentation measures whole grapheme clusters,
//! including when its scalar cursor falls within a joined emoji.
use crate::transcript::palette::Palette;
use ratatui::text::{Line, Span};

/// The labels painted around the draft.
pub struct Labels<'a> {
    /// The live activity row above the composer.
    pub activity: Option<&'a str>,
    /// Spinner phase for the two-tone pink `››` chevrons.
    pub phase: usize,
    /// The Vim mode indicator on the composer's rule.
    pub mode: Option<&'static str>,
    /// Whether the draft is empty (shows the faint placeholder after cursor).
    pub empty: bool,
    /// Active agent name for the `Ask <agent> anything` placeholder.
    pub agent: Option<&'a str>,
    /// Whether a turn is actively running (shows right-aligned `enter to queue`).
    pub running: bool,
    /// Bypass mode turns both horizontal composer rules red.
    pub bypass: bool,
}

/// Paint the editor region completely, including stale characters and borders.
pub fn paint(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    mut composer_rows: Vec<Line<'static>>,
    cursor_row: usize,
    p: Palette,
    labels: Labels<'_>,
    images: &mut crate::images::Images,
) {
    let Labels {
        activity,
        phase,
        mode,
        empty,
        agent,
        running,
        bypass,
    } = labels;
    use ratatui::{
        layout::{Margin, Rect},
        style::{Modifier, Style},
        widgets::{Block, Borders, Clear, Paragraph},
    };
    frame.render_widget(Clear, area);
    status(frame, area, activity, phase, p);
    let area = Rect {
        y: area.y.saturating_add(u16::from(activity.is_some())),
        height: area.height.saturating_sub(u16::from(activity.is_some())),
        ..area
    };
    frame.render_widget(Block::default().style(p.normal()), area);
    let rule_color = if bypass { p.bad } else { p.rule() };
    let mut block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(Style::default().fg(rule_color))
        .style(p.normal());
    if let Some(mode) = mode {
        block = block.title(Line::from(format!(" {mode} ")).style(p.normal().fg(p.accent)));
    }
    let inner = block.inner(area).inner(Margin::new(1, 0));
    frame.render_widget(block, area);
    let image_rows = (images.len() as u16).min(inner.height.saturating_sub(1));
    images.paint(
        frame,
        Rect {
            height: image_rows,
            ..inner
        },
        p,
    );
    let inner = Rect {
        y: inner.y.saturating_add(image_rows),
        height: inner.height.saturating_sub(image_rows),
        ..inner
    };
    frame.render_widget(
        Paragraph::new("> ").style(p.normal().fg(p.accent).add_modifier(Modifier::BOLD)),
        Rect {
            width: 2.min(inner.width),
            ..inner
        },
    );
    if empty && images.len() == 0 {
        if let Some(first) = composer_rows.first_mut() {
            let max = usize::from(inner.width.saturating_sub(3));
            if max > 0 {
                let target = agent
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
                    .unwrap_or("grapt");
                let placeholder = format!("Ask {target} anything");
                first.spans.push(Span::styled(
                    grapt_client::cells::cut(&placeholder, max),
                    p.normal().fg(p.muted),
                ));
            }
        }
    }
    let top = cursor_row.saturating_sub(usize::from(inner.height.saturating_sub(1)));
    let text_width = inner.width.saturating_sub(2);
    let queue_hint = "enter to queue";
    let show_queue = running && inner.height > 0 && text_width > (queue_hint.len() as u16 + 10);
    let rendered_rows: Vec<Line<'static>> = composer_rows
        .into_iter()
        .skip(top)
        .take(usize::from(inner.height))
        .collect();
    let first_width = rendered_rows.first().map_or(0, Line::width);
    frame.render_widget(
        Paragraph::new(rendered_rows),
        Rect {
            x: inner.x.saturating_add(2),
            width: text_width,
            ..inner
        },
    );
    if show_queue && first_width + queue_hint.len() + 2 <= usize::from(text_width) {
        let hint_w = queue_hint.len() as u16;
        frame.render_widget(
            Paragraph::new(queue_hint).style(p.normal().fg(p.muted)),
            Rect {
                x: inner.right().saturating_sub(hint_w),
                y: inner.y,
                width: hint_w,
                height: 1,
            },
        );
    }
}

pub fn area(
    viewport: ratatui::layout::Rect,
    rows: usize,
    recovery_rows: usize,
    switcher_rows: u16,
    activity: bool,
    footer_rows: u16,
) -> ratatui::layout::Rect {
    layout(
        viewport,
        rows,
        recovery_rows,
        switcher_rows,
        activity,
        None,
        footer_rows,
    )[2]
}

/// Full and immediate paints use the same top banner, composer, switcher and footer rows.
pub fn layout(
    viewport: ratatui::layout::Rect,
    rows: usize,
    recovery_rows: usize,
    switcher_rows: u16,
    activity: bool,
    input_band_rows: Option<u16>,
    footer_rows: u16,
) -> [ratatui::layout::Rect; 5] {
    use ratatui::layout::{Constraint, Direction, Layout};
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(recovery_rows as u16),
            Constraint::Min(1),
            Constraint::Length(
                input_band_rows.unwrap_or((rows.clamp(1, 5) as u16) + 2 + u16::from(activity)),
            ),
            Constraint::Length(switcher_rows),
            Constraint::Length(footer_rows),
        ])
        .split(viewport);
    [chunks[0], chunks[1], chunks[2], chunks[3], chunks[4]]
}

/// The live row repaints without revisiting history or the editable prompt.
pub fn status(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    label: Option<&str>,
    phase: usize,
    p: Palette,
) {
    let Some(label) = label else {
        return;
    };
    let row = ratatui::layout::Rect {
        height: area.height.min(1),
        ..area
    };
    frame.render_widget(ratatui::widgets::Clear, row);
    if label.is_empty() {
        frame.render_widget(ratatui::widgets::Block::default().style(p.normal()), row);
        return;
    }
    let (left_pink, right_pink) = if phase.is_multiple_of(2) {
        (p.accent, p.accent_light())
    } else {
        (p.accent_light(), p.accent)
    };
    let body = grapt_client::cells::cut(label, usize::from(row.width.saturating_sub(5)));
    let mut spans = vec![
        Span::styled(" ", p.normal()),
        Span::styled("›", p.normal().fg(left_pink)),
        Span::styled("›", p.normal().fg(right_pink)),
    ];
    if let Some((head, tail)) = body.split_once(" · ") {
        spans.push(Span::styled(format!(" {head}"), p.normal().fg(p.muted)));
        spans.push(Span::styled(format!(" · {tail}"), p.normal().fg(p.muted)));
    } else {
        spans.push(Span::styled(format!(" {body}"), p.normal().fg(p.muted)));
    }
    frame.render_widget(
        ratatui::widgets::Paragraph::new(Line::from(spans)).style(p.normal()),
        row,
    );
}
