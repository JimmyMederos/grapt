//! The editor owns text/history. Presentation measures whole grapheme clusters,
//! including when its scalar cursor falls within a joined emoji.
use crate::transcript::palette::Palette;
use grapt_client::cells::{cells, cut};
use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
};

/// Vertical layout regions shared by full frames and immediate repaints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Regions {
    pub banner: Rect,
    pub transcript: Rect,
    pub activity: Rect,
    pub strip: Rect,
    pub composer: Rect,
    pub footer: Rect,
}

/// The labels painted around the draft.
pub struct Labels<'a> {
    /// The Vim mode indicator on the composer's rule.
    pub mode: Option<&'static str>,
    /// Whether the draft is empty (shows the faint placeholder after cursor).
    pub empty: bool,
    /// Active agent name for the `Ask <agent> anything` placeholder.
    pub agent: Option<&'a str>,
    /// When viewing a helper, `(helper, lead)` produces `Message <helper> (<lead> sees this too)`.
    pub helper_of: Option<(&'a str, &'a str)>,
    /// When viewing a StateEngine seat, `(seat, harness)` produces `Message <seat> (<harness>)`.
    pub seat: Option<(&'a str, &'a str)>,
    /// Whether the draft contains at least one folded paste chip (`ctrl+o preview`).
    pub has_folded_paste: bool,
    /// Whether a turn is actively running (shows right-aligned `enter to queue`).
    pub running: bool,
    /// Bypass mode turns both horizontal composer rules red.
    pub bypass: bool,
    /// File references the picker inserted, marked like a typed `@query`.
    pub mentions: &'a [String],
}

/// Paint the editor region completely, including stale characters and borders.
pub fn paint(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    mut composer_rows: Vec<Line<'static>>,
    cursor_row: usize,
    p: Palette,
    labels: Labels<'_>,
    images: &mut crate::images::Images,
) {
    let Labels {
        mode,
        empty,
        agent,
        helper_of,
        seat,
        has_folded_paste,
        running,
        bypass,
        mentions,
    } = labels;
    use ratatui::{
        layout::Margin,
        widgets::{Block, Borders, Clear, Paragraph},
    };
    frame.render_widget(Clear, area);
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
    let image_count = images.len();
    let image_rows = (image_count as u16).min(inner.height.saturating_sub(1));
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
    // Prompt `>` appears on the first line only; continuation lines align at col 2.
    frame.render_widget(
        Paragraph::new("> ").style(p.normal().fg(p.accent).add_modifier(Modifier::BOLD)),
        Rect {
            width: 2.min(inner.width),
            height: 1.min(inner.height),
            ..inner
        },
    );
    if empty && image_count == 0 {
        if let Some(first) = composer_rows.first_mut() {
            let max = usize::from(inner.width.saturating_sub(3));
            if max > 0 {
                let placeholder = if let Some((seat, harness)) = seat {
                    format!("Message {seat} ({harness})")
                } else if let Some((helper, lead)) = helper_of {
                    format!("Message {helper} ({lead} sees this too)")
                } else {
                    let target = agent
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
                        .unwrap_or("grapt");
                    format!("Ask {target} anything")
                };
                first
                    .spans
                    .push(Span::styled(cut(&placeholder, max), p.normal().fg(p.muted)));
            }
        }
    }
    let total_rows = composer_rows.len();
    let text = text_area(area, image_count);
    let top = first_row(cursor_row, text.height);
    let text_width = text.width;
    let rendered_rows: Vec<Line<'static>> = composer_rows
        .into_iter()
        .skip(top)
        .take(usize::from(inner.height))
        .map(|line| style_paste_chips(style_mentions(line, p, mentions), p))
        .collect();
    let last_idx = rendered_rows.len().saturating_sub(1);
    let last_width = rendered_rows.last().map_or(0, Line::width);
    frame.render_widget(Paragraph::new(rendered_rows), text);
    paint_hint(
        frame,
        inner,
        (last_idx, last_width, text_width),
        (running, image_count, has_folded_paste, total_rows),
        p,
    );
}

/// Where the draft's rows are painted inside the composer `area`: beside the
/// prompt gutter, below any attachment rows, and inside the rules.
pub fn text_area(area: Rect, images: usize) -> Rect {
    use ratatui::widgets::{Block, Borders};
    let inner = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .inner(area)
        .inner(ratatui::layout::Margin::new(1, 0));
    let image_rows = u16::try_from(images)
        .unwrap_or(u16::MAX)
        .min(inner.height.saturating_sub(1));
    Rect {
        x: inner.x.saturating_add(2),
        y: inner.y.saturating_add(image_rows),
        width: inner.width.saturating_sub(2),
        height: inner.height.saturating_sub(image_rows),
    }
}

/// The first wrapped draft row shown, keeping the cursor's row in view.
pub fn first_row(cursor_row: usize, height: u16) -> usize {
    cursor_row.saturating_sub(usize::from(height.saturating_sub(1)))
}

fn paint_hint(
    frame: &mut ratatui::Frame<'_>,
    inner: Rect,
    geometry: (usize, usize, u16),
    flags: (bool, usize, bool, usize),
    p: Palette,
) {
    let (last_idx, last_width, text_width) = geometry;
    let (running, image_count, has_folded_paste, total_rows) = flags;
    let hint_owned;
    let hint = if running {
        Some("enter to queue")
    } else if image_count > 0 {
        hint_owned = if image_count == 1 {
            "1 image".to_owned()
        } else {
            format!("{image_count} images")
        };
        Some(hint_owned.as_str())
    } else if has_folded_paste {
        Some("ctrl+o preview")
    } else if total_rows > 1 {
        Some("enter send · shift+enter new line")
    } else {
        None
    };
    if let Some(hint) = hint {
        let hint_w = cells(hint);
        if inner.height > 0 && last_width + hint_w + 2 <= usize::from(text_width) {
            frame.render_widget(
                ratatui::widgets::Paragraph::new(hint).style(p.normal().fg(p.muted)),
                Rect {
                    x: inner.right().saturating_sub(hint_w as u16),
                    y: inner.y.saturating_add(last_idx as u16),
                    width: hint_w as u16,
                    height: 1,
                },
            );
        }
    }
}

#[cfg(test)]
mod slate_tests;

/// Mark `@query` words and inserted file references in slate. Only plain
/// draft text is marked; the cursor cell keeps its own style.
fn style_mentions(line: Line<'static>, p: Palette, inserted: &[String]) -> Line<'static> {
    let plain = p.normal();
    let mut out = Vec::with_capacity(line.spans.len());
    for span in line.spans {
        let ranges = if span.style == plain {
            mention_ranges(&span.content, inserted)
        } else {
            Vec::new()
        };
        if ranges.is_empty() {
            out.push(span);
            continue;
        }
        let text = span.content.as_ref();
        let mut at = 0;
        for (start, end) in ranges {
            if start > at {
                out.push(Span::styled(text[at..start].to_owned(), plain));
            }
            out.push(Span::styled(
                text[start..end].to_owned(),
                plain.fg(p.slate()),
            ));
            at = end;
        }
        if at < text.len() {
            out.push(Span::styled(text[at..].to_owned(), plain));
        }
    }
    Line::from(out).style(line.style)
}

/// Sorted, disjoint byte ranges of whitespace-bounded `@` words and inserted
/// references within `text`.
fn mention_ranges(text: &str, inserted: &[String]) -> Vec<(usize, usize)> {
    let bounded_before = |at: usize| {
        text[..at]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace)
    };
    let bounded_after = |at: usize| text[at..].chars().next().is_none_or(char::is_whitespace);
    let mut ranges = Vec::new();
    for (start, _) in text.match_indices('@') {
        if bounded_before(start) {
            let end = text[start..]
                .find(char::is_whitespace)
                .map_or(text.len(), |offset| start + offset);
            ranges.push((start, end));
        }
    }
    for reference in inserted.iter().filter(|reference| !reference.is_empty()) {
        for (start, _) in text.match_indices(reference.as_str()) {
            let end = start + reference.len();
            if bounded_before(start) && bounded_after(end) {
                ranges.push((start, end));
            }
        }
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Replace `⟦≡ pasted N lines #id⟧` tokens in composer lines with non-pink `code_tint` chips.
fn style_paste_chips(line: Line<'static>, p: Palette) -> Line<'static> {
    use crate::paste_fold::{CHIP_CLOSE, CHIP_OPEN};
    let has_open = line.spans.iter().any(|s| s.content.contains(CHIP_OPEN));
    if !has_open {
        return line;
    }
    let mut out: Vec<Span<'static>> = Vec::with_capacity(line.spans.len() + 4);
    for span in line.spans {
        let text = span.content.as_ref();
        if !text.contains(CHIP_OPEN) {
            out.push(span);
            continue;
        }
        let mut rest = text;
        while let Some(open) = rest.find(CHIP_OPEN) {
            if open > 0 {
                out.push(Span::styled(rest[..open].to_owned(), span.style));
            }
            let after_open = &rest[open..];
            if let Some(close_rel) = after_open.find(CHIP_CLOSE) {
                let end = close_rel + CHIP_CLOSE.len_utf8();
                let raw = &after_open[..end];
                if let Some(label) = crate::paste_fold::display_chip(raw) {
                    let chip_bg = p.code_tint();
                    let body = label.strip_prefix("≡ ").unwrap_or(&label);
                    let chip = p.normal().bg(chip_bg).fg(p.slate());
                    out.push(Span::styled(" ≡ ", chip));
                    out.push(Span::styled(format!("{body} "), chip));
                    rest = &after_open[end..];
                    continue;
                }
            }
            out.push(Span::styled(after_open.to_owned(), span.style));
            rest = "";
            break;
        }
        if !rest.is_empty() {
            out.push(Span::styled(rest.to_owned(), span.style));
        }
    }
    Line::from(out)
}

pub fn area(
    viewport: Rect,
    rows: usize,
    recovery_rows: usize,
    switcher_rows: u16,
    activity: bool,
    footer_rows: u16,
) -> Rect {
    layout(
        viewport,
        rows,
        recovery_rows,
        switcher_rows,
        activity,
        None,
        footer_rows,
    )
    .composer
}

/// Below this many rows the window is short: secondary rows collapse first
/// (the Agent Strip, then prompt growth), while the prompt, the active
/// work row, pending decisions and the status line naming the current agent
/// stay.
pub const SHORT_HEIGHT: u16 = 20;

/// How many draft rows the prompt grows to before it scrolls.
fn prompt_rows(viewport: Rect) -> usize {
    if viewport.height < SHORT_HEIGHT {
        3
    } else {
        8
    }
}

/// Full and immediate paints use the same banner, transcript, activity, Agent Strip,
/// composer (growing up to 8 lines, 3 in a short window), and footer rows.
pub fn layout(
    viewport: Rect,
    rows: usize,
    recovery_rows: usize,
    switcher_rows: u16,
    activity: bool,
    input_band_rows: Option<u16>,
    footer_rows: u16,
) -> Regions {
    use ratatui::layout::{Constraint, Direction, Layout};
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(recovery_rows as u16),
            Constraint::Min(1),
            Constraint::Length(u16::from(activity)),
            Constraint::Length(switcher_rows),
            Constraint::Length(
                input_band_rows.unwrap_or((rows.clamp(1, prompt_rows(viewport)) as u16) + 2),
            ),
            Constraint::Length(footer_rows),
        ])
        .split(viewport);
    Regions {
        banner: chunks[0],
        transcript: chunks[1],
        activity: chunks[2],
        strip: chunks[3],
        composer: chunks[4],
        footer: chunks[5],
    }
}

/// The live row repaints without revisiting history or the editable prompt.
/// On narrow terminals, drops `esc to stop` -> `esc`, then drops elapsed time.
pub fn status(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    label: Option<&str>,
    phase: usize,
    p: Palette,
) {
    let Some(label) = label else {
        return;
    };
    if area.is_empty() {
        return;
    }
    let row = Rect {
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
    let budget = usize::from(row.width.saturating_sub(5));
    let adapted = fit_activity_label(label, budget);
    let body = cut(&adapted, budget);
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

fn fit_activity_label(label: &str, budget: usize) -> String {
    if cells(label) <= budget {
        return label.to_owned();
    }
    // Step 1: shorten `esc to stop` -> `esc`.
    if let Some(prefix) = label.strip_suffix(" · esc to stop") {
        let short_esc = format!("{prefix} · esc");
        if cells(&short_esc) <= budget {
            return short_esc;
        }
        // Step 2: drop elapsed time segment before ` · esc`.
        if let Some((head, _elapsed)) = prefix.rsplit_once(" · ") {
            let head_esc = format!("{head} · esc");
            if cells(&head_esc) <= budget {
                return head_esc;
            }
            return head.to_owned();
        }
        return short_esc;
    }
    label.to_owned()
}
