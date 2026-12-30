//! Transcript rows named by what they show, so a selection that scrolls keeps
//! both its ends and can read the rows no longer on screen.
use super::{prose, Transcript};
use crate::transcript::palette::Palette;
use grapt_client::SliceKind;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// One laid-out row of the loaded page, ordered from oldest to newest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RowId {
    page: u64,
    cell: usize,
    row: usize,
}

impl Transcript {
    /// Counts the changes to the loaded text.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The painted row nearest to screen row `y`.
    pub fn row_at(&self, y: u16) -> Option<RowId> {
        let area = self.painted_area?;
        let last = self.painted.len().checked_sub(1)?;
        let row = self.painted[usize::from(y.saturating_sub(area.y)).min(last)];
        Some(self.name(row.cell, row.row))
    }

    /// Every painted row with the screen row showing it.
    pub fn shown_rows(&self) -> impl Iterator<Item = (u16, RowId)> + '_ {
        let top = self.painted_area.map_or(0, |area| area.y);
        (top..)
            .zip(&self.painted)
            .map(|(y, row)| (y, self.name(row.cell, row.row)))
    }

    /// Whether `row` still names a row of the page now loaded.
    pub fn holds(&self, row: RowId) -> bool {
        row.page == self.page && row.cell < self.cells.len()
    }

    fn name(&self, cell: usize, row: usize) -> RowId {
        RowId {
            page: self.page,
            cell,
            row,
        }
    }

    /// The text from one row and column to another, both included, wrapped as
    /// it is painted whether or not it is on screen.
    pub fn text_between(&mut self, first: (RowId, u16), last: (RowId, u16)) -> Option<String> {
        if !self.holds(first.0) || !self.holds(last.0) {
            return None;
        }
        let view = self.view.as_ref()?;
        let (width, palette) = (view.width, Palette::new(view.light));
        let mut lines = Vec::new();
        for index in first.0.cell..=last.0.cell {
            let kind = self.cells[index].slice.kind;
            let leads = self.starts_reply(index);
            for (row, line) in self.layout(index, width, palette).iter().enumerate() {
                let here = (index, row);
                if here < (first.0.cell, first.0.row) || here > (last.0.cell, last.0.row) {
                    continue;
                }
                let line = if kind == SliceKind::Text {
                    prose::line(line, row, leads, width, palette)
                } else {
                    line.clone()
                };
                let text: String = line.spans.iter().map(|span| &*span.content).collect();
                let start = if here == (first.0.cell, first.0.row) {
                    first.1
                } else {
                    0
                };
                let end = if here == (last.0.cell, last.0.row) {
                    last.1.saturating_add(1)
                } else {
                    u16::MAX
                };
                lines.push(columns(&text, start, end).trim_end().to_owned());
            }
        }
        let text = lines.join("\n");
        (!text.trim().is_empty()).then_some(text)
    }
}

/// The characters covering any column from `start` up to `end`.
fn columns(text: &str, start: u16, end: u16) -> String {
    let mut column = 0usize;
    text.graphemes(true)
        .filter(|grapheme| {
            let from = column;
            column += grapheme.width();
            from < usize::from(end) && column > usize::from(start)
        })
        .collect()
}
