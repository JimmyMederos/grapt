//! Markdown table column sizing and row layout.
use super::{wrap, wrapping, EventRows};
use crate::transcript::palette::Palette;
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct TableState {
    pub(super) in_head: bool,
    pub(super) header: Vec<Vec<Span<'static>>>,
    pub(super) rows: Vec<Vec<Vec<Span<'static>>>>,
    pub(super) current_row: Vec<Vec<Span<'static>>>,
    pub(super) current_cell: Vec<Span<'static>>,
}

impl EventRows {
    pub(super) fn render_table(&mut self, table: TableState) {
        let cols = table
            .header
            .len()
            .max(table.rows.iter().map(Vec::len).max().unwrap_or(0));
        if cols == 0 {
            return;
        }
        let q_spans = self.quote_prefix_spans();
        let avail = usize::from(self.width)
            .saturating_sub(self.quote_width())
            .max(1);
        let widths = table_column_widths(&table, cols, avail);
        if !table.header.is_empty() {
            emit_table_row(
                &table.header,
                &widths,
                true,
                &q_spans,
                self.palette,
                &mut self.rows,
            );
            let mut rule = q_spans.clone();
            for (c, &w) in widths.iter().enumerate() {
                if c > 0 {
                    rule.push(Span::styled("  ", self.palette.normal()));
                }
                rule.push(Span::styled(
                    "─".repeat(w),
                    self.palette.normal().fg(self.palette.faint()),
                ));
            }
            self.rows.push(Line::from(rule));
        }
        for row in &table.rows {
            emit_table_row(row, &widths, false, &q_spans, self.palette, &mut self.rows);
        }
        let max_w = usize::from(self.width.max(1));
        if self.rows.iter().any(|row| row.width() > max_w) {
            let drained = std::mem::take(&mut self.rows);
            for row in drained {
                if row.width() > max_w {
                    self.rows.extend(wrap(vec![row], self.width.max(1)));
                } else {
                    self.rows.push(row);
                }
            }
        }
    }
}

fn table_column_widths(table: &TableState, cols: usize, avail: usize) -> Vec<usize> {
    let cell_width =
        |cell: &[Span<'static>]| -> usize { cell.iter().map(|s| s.content.width()).sum() };
    let mut widths = vec![1usize; cols];
    for (i, cell) in table.header.iter().enumerate() {
        widths[i] = widths[i].max(cell_width(cell));
    }
    for row in &table.rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell_width(cell));
        }
    }
    let total_gaps = cols.saturating_sub(1) * 2;
    let budget = avail.saturating_sub(total_gaps).max(cols);
    while widths.iter().sum::<usize>() > budget {
        let Some((idx, _)) = widths.iter().enumerate().max_by_key(|&(_, w)| *w) else {
            break;
        };
        if widths[idx] <= 3 {
            break;
        }
        widths[idx] -= 1;
    }
    widths
}

fn emit_table_row(
    cells: &[Vec<Span<'static>>],
    widths: &[usize],
    bold: bool,
    q_spans: &[Span<'static>],
    palette: Palette,
    rows: &mut Vec<Line<'static>>,
) {
    let cols = widths.len();
    let wrapped: Vec<Vec<Line<'static>>> = (0..cols)
        .map(|c| {
            let mut spans = cells.get(c).cloned().unwrap_or_default();
            if bold {
                for span in &mut spans {
                    span.style = span.style.fg(palette.text).add_modifier(Modifier::BOLD);
                }
            }
            let w = widths[c].max(1) as u16;
            let lines = wrapping::prose(vec![Line::from(spans)], w);
            if lines.is_empty() {
                vec![Line::default()]
            } else {
                lines
            }
        })
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
    for line_idx in 0..height {
        let mut out = q_spans.to_vec();
        for (c, col_lines) in wrapped.iter().enumerate() {
            if c > 0 {
                out.push(Span::styled("  ", palette.normal()));
            }
            let line = col_lines.get(line_idx).cloned().unwrap_or_default();
            let w: usize = line.spans.iter().map(|s| s.content.width()).sum();
            out.extend(line.spans);
            let pad = widths[c].saturating_sub(w);
            if pad > 0 && c + 1 < cols {
                out.push(Span::styled(" ".repeat(pad), palette.normal()));
            }
        }
        rows.push(Line::from(out));
    }
}
