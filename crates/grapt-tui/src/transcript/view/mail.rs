//! Injected mail envelopes share the transcript's retained source and disclosure.
use super::*;

fn body(source: &str, width: u16, expanded: bool, palette: Palette) -> Vec<Line<'static>> {
    let inset = if width > 2 { "  " } else { "" };
    let available = width.saturating_sub(inset.len() as u16).max(1);
    let mut rows = Vec::new();
    let mut lines = source.lines().peekable();
    while let Some(line) = lines.next() {
        let wrapped = markdown::wrap(
            vec![Line::styled(markdown::literal(line), palette.normal())],
            available,
        );
        let remaining = if expanded {
            wrapped.len()
        } else {
            2 - rows.len()
        };
        let more = wrapped.len() > remaining || lines.peek().is_some();
        rows.extend(wrapped.into_iter().take(remaining).map(|mut row| {
            row.spans.insert(0, Span::raw(inset));
            row
        }));
        if !expanded && rows.len() == 2 {
            if more {
                if let Some(last) = rows.last_mut() {
                    *last = Line::styled(
                        format!(
                            "{}…",
                            grapt_client::cells::cut(
                                &last.to_string(),
                                usize::from(width.saturating_sub(1))
                            )
                        ),
                        palette.normal().fg(palette.muted),
                    );
                }
            }
            break;
        }
    }
    rows
}

impl Transcript {
    pub(super) fn mail(&mut self, index: usize, width: u16, palette: Palette) -> bool {
        let cell = &self.cells[index];
        let Some((sender, source)) = disclosure::envelope(&cell.slice) else {
            return false;
        };
        let disclosure = if cell.expanded { "▾" } else { "▸" };
        let mut style = palette.normal().fg(palette.muted);
        if self.tool_focus == Some(disclosure::Focus::Mail(index)) {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        let mut rows = vec![Line::styled(
            prose::fit(
                &format!(
                    "✉ Message received from {} {disclosure}",
                    markdown::literal(sender)
                ),
                width,
            ),
            style,
        )];
        rows.extend(body(source, width, cell.expanded, palette));
        if cell.slice.truncated_bytes > 0 {
            rows.push(Line::styled(
                prose::fit(
                    &format!("[{} source bytes omitted]", cell.slice.truncated_bytes),
                    width,
                ),
                palette.normal().fg(palette.bad),
            ));
        }
        self.paint_epoch = self.paint_epoch.saturating_add(1);
        let height = rows.len();
        let cell = &mut self.cells[index];
        cell.cache = Some(CachedOutput {
            width,
            theme: palette.light,
            rendered: rows,
            row_epochs: vec![self.paint_epoch; height],
            source_end: cell.shown,
            markdown: None,
        });
        cell.height = Some((width, height));
        self.remember_cache(index);
        true
    }
}
