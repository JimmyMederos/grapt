//! Bounded read-only command results; no editor or protocol ownership.
use crate::transcript::palette::Palette;
use crossterm::event::KeyCode;
use ratatui::{
    layout::Rect,
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

const MAX_BYTES: usize = 262_144;
const MAX_ROWS: usize = 8_192;
const MAX_WRAPPED: usize = 65_536;
/// The most display bytes `literal` turns one source byte into: a one-byte
/// control character is shown as `\u{7f}`.
const MAX_ESCAPE: usize = 6;
const TRUNCATED: &str = "[Result truncated in this view]";

/// What a pane retains.
#[derive(Clone, Copy)]
struct Bounds {
    rows: usize,
    wrapped: usize,
    /// Count the bytes of the text rows came from, not of their display.
    by_source: bool,
}

/// An ordinary result: bounded by its display.
const RESULT: Bounds = Bounds {
    rows: MAX_ROWS,
    wrapped: MAX_WRAPPED,
    by_source: false,
};

/// Safety details: bounded by the bytes of their text alone, never by how
/// it displays or how many lines it has. Each retained row costs at least
/// its line break, and wraps to at most its display bytes, at most
/// `MAX_ESCAPE` per source byte, plus one physical row.
const SAFETY: Bounds = Bounds {
    rows: MAX_BYTES,
    wrapped: (MAX_ESCAPE + 1) * MAX_BYTES,
    by_source: true,
};

pub struct Pane {
    rows: Vec<String>,
    bounds: Bounds,
    wrapped: Vec<String>,
    width: usize,
    scroll: usize,
    page: usize,
}
impl Pane {
    pub fn new(rows: Vec<String>) -> Self {
        Self::bounded(rows, RESULT)
    }

    /// Whether an ordinary result starting with `rows` shows all of them.
    pub fn shows_all(rows: &[String]) -> bool {
        let kept = Self::new(rows.to_vec()).rows;
        kept.iter().eq(rows
            .iter()
            .map(|row| crate::transcript::markdown::literal(row))
            .collect::<Vec<_>>()
            .iter())
    }

    /// The safety details of an effect that cannot be undone, such as a
    /// rewind's reopened prompt. Bounded by the bytes of its text alone, so
    /// text within that bound, which every prompt is, is never cut by its
    /// line count or by how its control characters display.
    pub fn safety(rows: Vec<String>) -> Self {
        Self::bounded(rows, SAFETY)
    }

    fn bounded(rows: Vec<String>, bounds: Bounds) -> Self {
        let mut kept = Vec::new();
        let mut bytes = 0;
        let mut rows = rows.into_iter().peekable();
        while let Some(mut row) = rows.next() {
            let remaining = MAX_BYTES.saturating_sub(bytes);
            let truncated = if bounds.by_source {
                let truncated = cut(&mut row, remaining);
                bytes += row.len();
                row = crate::transcript::markdown::literal(&row).into_owned();
                truncated
            } else {
                row = crate::transcript::markdown::literal(&row).into_owned();
                let truncated = cut(&mut row, remaining);
                bytes += row.len();
                truncated
            };
            kept.push(row);
            if truncated
                || ((kept.len() >= bounds.rows || bytes >= MAX_BYTES) && rows.peek().is_some())
            {
                kept.push(TRUNCATED.into());
                break;
            }
        }
        Self {
            rows: kept,
            bounds,
            wrapped: Vec::new(),
            width: 0,
            scroll: 0,
            page: 1,
        }
    }
    pub fn replace(&mut self, rows: Vec<String>) -> bool {
        let mut next = Self::bounded(rows, self.bounds);
        if next.rows == self.rows {
            return false;
        }
        next.scroll = self.scroll;
        *self = next;
        true
    }
    pub fn key(&mut self, key: KeyCode) -> bool {
        match key {
            KeyCode::Esc => return true,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(self.page),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(self.page),
            KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Home => self.scroll = 0,
            KeyCode::End => self.scroll = usize::MAX,
            _ => {}
        }
        false
    }
    pub fn draw(&mut self, frame: &mut Frame<'_>, mut area: Rect, p: Palette) {
        if area.width < 30 || area.height < 7 {
            area = frame.area();
        }
        frame.render_widget(Clear, area);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(" Command result ")
            .style(p.normal());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let content = Rect {
            height: inner.height.saturating_sub(2),
            ..inner
        };
        let width = usize::from(content.width.max(1));
        if self.width != width {
            self.width = width;
            self.wrapped.clear();
            for row in &self.rows {
                // Each logical row is already bounded. Bound physical rows too
                // so a one-column terminal cannot multiply retained output.
                let wrapped = grapt_client::cells::wrap(row, width);
                self.wrapped.extend(
                    wrapped
                        .into_iter()
                        .take(self.bounds.wrapped.saturating_sub(self.wrapped.len())),
                );
                if self.wrapped.len() >= self.bounds.wrapped {
                    self.wrapped.push(TRUNCATED.into());
                    break;
                }
            }
        }
        self.page = usize::from(content.height).saturating_sub(1).max(1);
        self.scroll = self.scroll.min(
            self.wrapped
                .len()
                .saturating_sub(usize::from(content.height)),
        );
        let end = self
            .scroll
            .saturating_add(usize::from(content.height))
            .min(self.wrapped.len());
        frame.render_widget(
            Paragraph::new(self.wrapped[self.scroll..end].join("\n")),
            content,
        );
        frame.render_widget(
            Paragraph::new(format!(
                "Rows {}-{}/{} · PgUp/PgDn\nHome/End · Esc close",
                self.scroll + usize::from(end > self.scroll),
                end,
                self.wrapped.len()
            ))
            .style(p.normal().fg(p.accent)),
            Rect {
                y: content.bottom(),
                height: inner.height.min(2),
                ..inner
            },
        );
    }
}

/// Cut `row` to at most `limit` bytes on a character boundary; whether it
/// was cut.
fn cut(row: &mut String, limit: usize) -> bool {
    if row.len() <= limit {
        return false;
    }
    let mut end = limit;
    while !row.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    row.truncate(end);
    true
}

#[cfg(test)]
mod tests;
