//! The multi-line editor's presentation, shared by the form answer editor and
//! the TUI's composer. It measures whole grapheme clusters, including when the
//! editor's scalar cursor falls within a joined emoji.
use crate::transcript::{
    markdown::{literal, wrap},
    palette::Palette,
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use ratatui_textarea::TextArea;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The editor's rows wrapped to `width`, with the cursor's cluster and any
/// selected text highlighted, and the row that holds the cursor.
pub fn rows(editor: &TextArea<'_>, width: u16, palette: Palette) -> (Vec<Line<'static>>, usize) {
    let ratatui_textarea::DataCursor(row, column) = editor.cursor();
    let normal = palette.normal();
    let cursor = normal.bg(palette.accent).add_modifier(Modifier::BOLD);
    let selected = normal.bg(palette.selection());
    let selection = editor.selection_range();
    let mut lines = Vec::new();
    for (index, line) in editor.lines().iter().enumerate() {
        let marked = selection.and_then(|range| selected_bytes(line, index, range));
        if index != row {
            lines.push(match marked {
                Some(marked) => styled(line, &[(marked, selected)], normal),
                None => Line::styled(literal(line), normal),
            });
            continue;
        }
        let byte = byte_at(line, column);
        let cluster = line
            .grapheme_indices(true)
            .find(|(start, glyph)| *start <= byte && byte < start + glyph.len())
            .map_or(line.len()..line.len(), |(start, glyph)| {
                start..start + glyph.len()
            });
        let at_end = cluster.is_empty();
        let mut marks = Vec::with_capacity(2);
        if !at_end {
            marks.push((cluster, cursor));
        }
        marks.extend(marked.map(|marked| (marked, selected)));
        let mut styled = styled(line, &marks, normal);
        if at_end {
            styled.spans.push(Span::styled(" ", cursor));
        }
        lines.push(styled);
    }
    let rows = wrap(lines, width);
    let cursor_row = rows
        .iter()
        .position(|line| {
            line.spans
                .iter()
                .any(|span| span.style.bg == Some(palette.accent))
        })
        .unwrap_or(0);
    (rows, cursor_row)
}

/// The text the editor has selected, joined with newlines.
pub fn selected_text(editor: &TextArea<'_>) -> Option<String> {
    let range = editor.selection_range()?;
    let text = editor
        .lines()
        .iter()
        .enumerate()
        .filter(|(index, _)| (range.0 .0..=range.1 .0).contains(index))
        .map(|(index, line)| selected_bytes(line, index, range).map_or("", |bytes| &line[bytes]))
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

/// The draft position `(row, column)` painted at visual `row` and cell
/// `column` of [`rows`] wrapped to `width`, replaying its breaks. A cell past
/// a row's text answers the end of that row.
pub fn position(editor: &TextArea<'_>, width: u16, row: usize, column: u16) -> (usize, usize) {
    let width = usize::from(width.max(1));
    let column = usize::from(column);
    let ratatui_textarea::DataCursor(cursor_row, cursor_column) = editor.cursor();
    let lines = editor.lines();
    let mut visual = 0;
    for (index, line) in lines.iter().enumerate() {
        let mut used = 0;
        let mut at = 0;
        let mut cells: Vec<usize> = Vec::new();
        for glyph in line.graphemes(true) {
            cells.extend(literal(glyph).graphemes(true).map(UnicodeWidthStr::width));
            for cost in cells.drain(..) {
                if used + cost > width && used > 0 {
                    if visual == row {
                        return (index, at);
                    }
                    visual += 1;
                    used = 0;
                }
                let painted = if cost > width { 1 } else { cost };
                if visual == row && column < used + painted {
                    return (index, at);
                }
                used += painted;
            }
            at += glyph.chars().count();
        }
        // The cursor at the end of its row paints one more cell there.
        if index == cursor_row && cursor_column >= at && used + 1 > width && used > 0 {
            if visual == row {
                return (index, at);
            }
            visual += 1;
        }
        if visual == row {
            return (index, at);
        }
        visual += 1;
    }
    let last = lines.len().saturating_sub(1);
    (last, lines.get(last).map_or(0, |line| line.chars().count()))
}

fn byte_at(line: &str, column: usize) -> usize {
    line.char_indices()
        .nth(column)
        .map_or(line.len(), |(byte, _)| byte)
}

/// The bytes of row `index` inside a `(start, end)` character selection.
fn selected_bytes(
    line: &str,
    index: usize,
    ((first_row, first), (last_row, last)): ((usize, usize), (usize, usize)),
) -> Option<Range<usize>> {
    if index < first_row || index > last_row {
        return None;
    }
    let start = if index == first_row {
        byte_at(line, first)
    } else {
        0
    };
    let end = if index == last_row {
        byte_at(line, last)
    } else {
        line.len()
    };
    (start < end).then_some(start..end)
}

/// `line` with each byte range in `marks` given its style; earlier marks win
/// where ranges overlap.
fn styled<'a>(line: &'a str, marks: &[(Range<usize>, Style)], normal: Style) -> Line<'a> {
    let mut edges = vec![0, line.len()];
    for (range, _) in marks {
        edges.extend([range.start, range.end]);
    }
    edges.sort_unstable();
    edges.dedup();
    let spans = edges
        .windows(2)
        .map(|pair| {
            let style = marks
                .iter()
                .find(|(range, _)| range.start <= pair[0] && pair[1] <= range.end)
                .map_or(normal, |(_, style)| *style);
            Span::styled(literal(&line[pair[0]..pair[1]]), style)
        })
        .collect::<Vec<_>>();
    Line::from(spans)
}
