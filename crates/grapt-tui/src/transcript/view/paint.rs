//! Retained and full-frame transcript painting and test row rendering.
use super::{prose, PaintedRow, Transcript, Window};
use crate::transcript::palette::Palette;
use grapt_client::SliceKind;
use ratatui::{layout::Rect, text::Line, Frame};

impl Transcript {
    /// Full UI frames start with a cleared buffer; stream frames retain the canvas.
    pub fn paint(&mut self, frame: &mut Frame<'_>, area: Rect, palette: Palette) {
        self.paint_rows(frame, area, palette, false, None);
    }

    pub fn paint_changed(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        palette: Palette,
        previous: Option<&ratatui::buffer::Buffer>,
    ) {
        self.paint_rows(frame, area, palette, true, previous);
    }

    /// What the last [`Self::paint_changed`] wrote; the rest of its area still
    /// shows what the retained canvas held.
    pub fn damage(&self) -> &[Rect] {
        &self.raster.damage
    }

    fn paint_live_compaction(&self, frame: &mut Frame<'_>, area: Rect, palette: Palette) -> Rect {
        // A live advisory phase has no durable message identity. Reserve one
        // row without inserting a synthetic history record or disclosure hit.
        let live = self.live_compaction.filter(|_| {
            !self.cells.iter().any(|cell| {
                cell.slice
                    .compaction
                    .as_ref()
                    .is_some_and(|c| c.phase == grapt_client::wire::CompactionPhase::Running)
            })
        });
        if let Some(observed) = live.filter(|_| area.height > 0) {
            let row = Rect {
                y: area.bottom().saturating_sub(1),
                height: 1,
                ..area
            };
            clear_row(frame, row, palette);
            frame.render_widget(
                Line::styled(
                    prose::fit(
                        &format!(
                            "◇ Compacting… · observed {}s",
                            self.clock.saturating_sub(observed).as_secs()
                        ),
                        area.width,
                    ),
                    palette.normal().fg(palette.muted),
                ),
                row,
            );
            Rect {
                height: area.height.saturating_sub(1),
                ..area
            }
        } else {
            area
        }
    }

    fn paint_rows(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        palette: Palette,
        retained: bool,
        canvas: Option<&ratatui::buffer::Buffer>,
    ) {
        let whole = area;
        let area = self.paint_live_compaction(frame, whole, palette);
        self.window(area.width, area.height, palette);
        self.raster.begin(area, palette);
        if area != whole {
            self.raster.damage.push(Rect {
                y: area.bottom(),
                height: whole.height.saturating_sub(area.height),
                ..whole
            });
        }
        let damage = retained && self.painted_area == Some(area);
        let previous = self.painted.len();
        self.painted_area = Some(area);
        if area.is_empty() {
            self.painted.clear();
            self.raster.finish();
            return;
        }
        let mut shown = 0;
        for position in 0..self.window.len() {
            let slot = if self.from_top {
                position
            } else {
                self.window.len() - position - 1
            };
            let Window { index, start, end } = self.window[slot];
            self.layout(index, area.width, palette);
            let kind = self.cells[index].slice.kind;
            let first = self.starts_reply(index);
            if let Some(cache) = &self.cells[index].cache {
                for row in start..end {
                    let line = || {
                        let source = &cache.rows(kind)[row];
                        if kind == SliceKind::Text {
                            std::borrow::Cow::Owned(prose::line(
                                source, row, first, area.width, palette,
                            ))
                        } else {
                            std::borrow::Cow::Borrowed(source)
                        }
                    };
                    let key = PaintedRow {
                        cell: index,
                        row,
                        epoch: cache.row_epochs[row + usize::from(kind == SliceKind::Text)],
                    };
                    let changed = self.painted.get(shown) != Some(&key);
                    let line_area = Rect {
                        y: area.y.saturating_add(shown as u16),
                        height: 1,
                        ..area
                    };
                    if !retained {
                        frame.render_widget(line().as_ref(), line_area);
                        self.raster.keep(key, line_area);
                    } else if !damage || changed {
                        self.raster.paint(
                            frame.buffer_mut(),
                            line_area,
                            key,
                            line().as_ref(),
                            palette,
                            canvas,
                        );
                    } else {
                        self.raster.keep(key, line_area);
                    }
                    if let Some(old) = self.painted.get_mut(shown) {
                        *old = key;
                    } else {
                        self.painted.push(key);
                    }
                    shown += 1;
                }
            }
        }
        if retained {
            let clear_end = if damage {
                previous.min(usize::from(area.height))
            } else {
                usize::from(area.height)
            };
            for row in shown..clear_end {
                let row = Rect {
                    y: area.y.saturating_add(row as u16),
                    height: 1,
                    ..area
                };
                clear_row(frame, row, palette);
                self.raster.damage.push(row);
            }
        }
        self.painted.truncate(shown);
        self.raster.finish();
    }

    #[cfg(test)]
    pub fn visible(&mut self, width: u16, height: u16, palette: Palette) -> Vec<Line<'static>> {
        self.window(width, height, palette);
        let mut rows = Vec::new();
        for position in 0..self.window.len() {
            let slot = if self.from_top {
                position
            } else {
                self.window.len() - position - 1
            };
            let Window { index, start, end } = self.window[slot];
            let kind = self.cells[index].slice.kind;
            let first = self.starts_reply(index);
            rows.extend(
                self.layout(index, width, palette)[start..end]
                    .iter()
                    .enumerate()
                    .map(|(offset, line)| {
                        if kind == SliceKind::Text {
                            prose::line(line, start + offset, first, width, palette)
                        } else {
                            line.clone()
                        }
                    }),
            );
        }
        rows
    }
}

fn clear_row(frame: &mut Frame<'_>, area: Rect, palette: Palette) {
    use ratatui::widgets::{Block, Clear};
    frame.render_widget(Clear, area);
    frame.render_widget(Block::default().style(palette.normal()), area);
}
