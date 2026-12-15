//! Cell height estimation and cached row layout for the transcript view.
use super::{
    agent, disclosure, image_card, input_blocks, notices, plan, prose, tools, CachedOutput, Cell,
    Transcript,
};
use crate::transcript::{markdown, palette::Palette};
use grapt_client::{
    projection::{Mark, ToolPhase},
    SliceKind,
};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

impl Transcript {
    pub(super) fn layout(
        &mut self,
        index: usize,
        width: u16,
        palette: Palette,
    ) -> &[Line<'static>] {
        // Reasoning has no transcript rows; folded children retain their sources.
        if self.cells[index].slice.kind == SliceKind::Reasoning || self.hidden_tool(index) {
            return &[];
        }
        let cell = &self.cells[index];
        let sealed = cell.committed.last().map_or(cell.shown, |line| line.end);
        let end = sealed.max(cell.provisional.min(cell.slice.text.len()));
        // A provisional partial line renders fresh and keeps no incremental
        // state: the next sealed line renders from sealed source only.
        let provisional = end > sealed;
        let valid = self.cells[index].cache.as_ref().is_some_and(|cache| {
            cache.width == width && cache.theme == palette.light && cache.source_end == end
        });
        if !valid {
            if self.layout_special_cell(index, width, palette) {
                return self.cells[index]
                    .cache
                    .as_ref()
                    .map(|cache| cache.rendered.as_slice())
                    .unwrap_or_default();
            }
            self.paint_epoch = self.paint_epoch.saturating_add(1);
            let epoch = self.paint_epoch;
            crate::transcript::profile::layout(false);
            let old = self.cells[index]
                .cache
                .take()
                .filter(|cache| cache.width == width && cache.theme == palette.light);
            let cell = &self.cells[index];
            if cell.slice.tool_phase == Some(ToolPhase::Streaming) {
                self.cells[index].cache = Some(CachedOutput {
                    width,
                    theme: palette.light,
                    rendered: Vec::new(),
                    row_epochs: Vec::new(),
                    source_end: end,
                    markdown: None,
                });
                return &[];
            }
            let (text, mark_offset) = tools::detail(&cell.slice, &cell.slice.text[..end]);
            let kind = cell.slice.kind;
            let mut rows = self.layout_heading(index, width, palette);
            let mut incremental = None;
            let mut row_epochs = Vec::new();
            if input_blocks::is_prompt(kind) {
                rows = input_blocks::rows(kind, text, width, palette);
            } else if kind == SliceKind::System {
                rows = notices::rows(text, width, palette);
            } else if kind == SliceKind::Text {
                let mut state = markdown::Incremental::default();
                if let Some(mut old) = old.filter(|_| !provisional) {
                    if let Some(previous) = old.markdown.take() {
                        rows = old.rendered;
                        row_epochs = old.row_epochs;
                        state = previous;
                    }
                }
                let retained = state.append(
                    &self.renderer,
                    text,
                    prose::width(width),
                    palette,
                    &mut rows,
                );
                row_epochs.truncate(retained);
                incremental = (!provisional).then_some(state);
            } else {
                rows.extend(literal_body(cell, text, mark_offset, width, palette));
            }
            if cell.slice.truncated_bytes > 0 {
                rows.push(Line::styled(
                    format!("[{} source bytes omitted]", cell.slice.truncated_bytes),
                    palette.normal().fg(palette.bad),
                ));
            }
            if kind != SliceKind::Tool || self.tool_separator(index) {
                rows.push(Line::default());
            }
            row_epochs.resize(rows.len(), epoch);
            self.cells[index].height =
                Some((width, rows.len() - usize::from(kind == SliceKind::Text)));
            self.cells[index].cache = Some(CachedOutput {
                width,
                theme: palette.light,
                rendered: rows,
                row_epochs,
                source_end: end,
                markdown: incremental,
            });
            self.remember_cache(index);
        }
        match &self.cells[index].cache {
            Some(cache) => cache.rows(self.cells[index].slice.kind),
            None => &[],
        }
    }

    fn layout_special_cell(&mut self, index: usize, width: u16, palette: Palette) -> bool {
        self.compaction(index, width, palette)
            || self.inline_diff(index, width, palette)
            || self.plan_cell(index, width, palette)
            || self.agent_cell(index, width, palette)
            || self.image_cell(index, width, palette)
            || self.footer(index, width, palette)
            || self.mail(index, width, palette)
            || self.collapsed_automated(index, width, palette)
            || self.collapsed_tool(index, width, palette)
    }

    fn layout_heading(&self, index: usize, width: u16, palette: Palette) -> Vec<Line<'static>> {
        let cell = &self.cells[index];
        let kind = cell.slice.kind;
        let heading = match kind {
            SliceKind::AssistantFooter => "",
            SliceKind::User => "You",
            SliceKind::Automated => "Automated prompt · F8 collapse",
            SliceKind::SeatStartup => "Seat startup prompt · F8 collapse",
            SliceKind::Text => "",
            SliceKind::Reasoning => {
                if cell.slice.closed {
                    "Reasoning · complete"
                } else {
                    "Thinking…"
                }
            }
            SliceKind::Tool => "Tool",
            SliceKind::System => "Session",
            SliceKind::Shell => "Shell · ran directly",
            SliceKind::Unsupported => "Unsupported",
        };
        let mut rows = vec![Line::from(Span::styled(
            heading,
            palette
                .normal()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ))];
        if kind == SliceKind::Tool {
            rows = self.tool_heading(
                index,
                true,
                width,
                palette,
                self.tool_focus == Some(disclosure::Focus::Tool(index)),
            );
        }
        rows
    }

    fn inline_card_height(&mut self, index: usize, width: u16) -> Option<usize> {
        let cell = &self.cells[index];
        let is_plan = plan::is_plan(&cell.slice);
        let is_agent = !cell.expanded && agent::is_agent_card(&cell.slice);
        let is_image = !cell.expanded && image_card::is_image_card(&cell.slice);
        if !is_plan && !is_agent && !is_image {
            return None;
        }
        if let Some((cached_width, height)) = cell.height {
            if cached_width == width {
                return Some(height);
            }
        }
        let p = Palette::new(false);
        let height = if is_plan {
            plan::rows(&cell.slice, width, p).len()
        } else if is_agent {
            agent::rows(&cell.slice, width, p).len()
        } else {
            image_card::rows(&cell.slice, width, p).len()
        };
        self.cells[index].height = Some((width, height));
        Some(height)
    }

    pub(super) fn height(&mut self, index: usize, width: u16) -> usize {
        if self.hidden_tool(index) {
            return 0;
        }
        let cell = &self.cells[index];
        if cell.slice.kind == SliceKind::Reasoning {
            return 0;
        }
        if cell.slice.compaction.is_some() {
            self.compaction(index, width, Palette::new(false));
            return self.cells[index]
                .cache
                .as_ref()
                .map_or(1, |cache| cache.rendered.len());
        }
        if let Some(diff) = &cell.diff {
            return diff.height();
        }
        if let Some(height) = self.inline_card_height(index, width) {
            return height;
        }
        let cell = &self.cells[index];
        if disclosure::envelope(&cell.slice).is_some() {
            if let Some((cached_width, height)) = cell.height {
                if cached_width == width {
                    return height;
                }
            }
            self.mail(index, width, Palette::new(false));
            return self.cells[index]
                .cache
                .as_ref()
                .map_or(0, |cache| cache.rendered.len());
        }
        if self.closed_group(index) {
            return self
                .tool_heading(index, false, width, Palette::new(false), false)
                .len();
        }
        if cell.slice.kind == SliceKind::AssistantFooter {
            if let Some((cached_width, height)) = cell.height {
                if cached_width == width {
                    return height;
                }
            }
            let height = cell.slice.footer.as_deref().map_or(0, |footer| {
                crate::transcript::turn_footer::reply(footer, width, Palette::new(false)).len()
            });
            self.cells[index].height = Some((width, height));
            return height;
        }
        if !cell.expanded {
            if matches!(
                cell.slice.kind,
                SliceKind::Automated | SliceKind::SeatStartup
            ) {
                return 1;
            }
            if cell.slice.kind == SliceKind::Tool {
                return self
                    .tool_heading(index, false, width, Palette::new(false), false)
                    .len();
            }
        }
        if let Some((cached_width, height)) = cell.height {
            if cached_width == width {
                return height;
            }
        }
        crate::transcript::profile::layout(true);
        if cell.slice.tool_phase == Some(ToolPhase::Streaming) {
            return self
                .tool_heading(index, cell.expanded, width, Palette::new(false), false)
                .len();
        }
        let end = cell.committed.last().map_or(cell.shown, |line| line.end);
        let text = &cell.slice.text[..end];
        let height = self.visible_text_height(index, width, text);
        self.cells[index].height = Some((width, height));
        height
    }

    fn visible_text_height(&self, index: usize, width: u16, text: &str) -> usize {
        let cell = &self.cells[index];
        if input_blocks::is_prompt(cell.slice.kind) {
            let height = input_blocks::rows(cell.slice.kind, text, width, Palette::new(false))
                .len()
                + 1
                + usize::from(cell.slice.truncated_bytes > 0);
            return height;
        }
        if cell.slice.kind == SliceKind::System {
            let height = notices::rows(text, width, Palette::new(false)).len()
                + 1
                + usize::from(cell.slice.truncated_bytes > 0);
            return height;
        }
        let (text, _) = tools::detail(&cell.slice, text);
        let body = if cell.slice.kind == SliceKind::Text {
            self.renderer.height(text, prose::width(width))
        } else {
            markdown::wrap(
                text.split('\n')
                    .map(|line| Line::raw(markdown::literal(line)))
                    .collect(),
                if cell.slice.kind == SliceKind::Tool {
                    width.saturating_sub(3)
                } else {
                    width
                },
            )
            .len()
        };
        let heading = if cell.slice.kind == SliceKind::Tool {
            self.tool_heading(index, true, width, Palette::new(false), false)
                .len()
        } else if cell.slice.kind == SliceKind::Text {
            0
        } else {
            1
        };
        let separator = cell.slice.kind != SliceKind::Tool || self.tool_separator(index);
        body + heading + usize::from(separator) + usize::from(cell.slice.truncated_bytes > 0)
    }

    /// Total rendered rows up to `cap`, stopping as soon as the sum reaches
    /// `cap` so large transcripts stay O(viewport).
    pub fn content_rows_bounded(&mut self, width: u16, cap: usize) -> usize {
        if self.cells.is_empty() || width == 0 || cap == 0 {
            return 0;
        }
        let mut total = 0usize;
        for index in 0..self.cells.len() {
            total = total.saturating_add(self.height(index, width));
            if total >= cap {
                return cap;
            }
        }
        total
    }
}

fn literal_body(
    cell: &Cell,
    text: &str,
    mark_offset: usize,
    width: u16,
    palette: Palette,
) -> Vec<Line<'static>> {
    let kind = cell.slice.kind;
    let mut literal = Vec::new();
    for (i, line) in text.split('\n').enumerate() {
        let color = match cell.slice.marks.get(i + mark_offset) {
            Some(Mark::Insert) => palette.good,
            Some(Mark::Delete) => palette.bad,
            Some(Mark::Header) => palette.accent,
            _ => palette.text,
        };
        literal.push(Line::styled(
            markdown::literal(line),
            palette.normal().fg(color),
        ));
    }
    let detail_width = if kind == SliceKind::Tool {
        width.saturating_sub(3)
    } else {
        width
    };
    let mut body = markdown::wrap(literal, detail_width);
    if kind == SliceKind::Tool {
        for line in &mut body {
            line.spans
                .insert(0, Span::styled("  │", palette.normal().fg(palette.muted)));
        }
    }
    body
}
