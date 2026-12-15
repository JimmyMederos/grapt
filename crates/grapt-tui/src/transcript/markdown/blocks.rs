//! Block formatting for list items, paragraphs, callouts, task markers, and URLs.
use super::{wrap, wrapping, EventRows, ItemPrefix, ListKind, QuoteKind};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

impl EventRows {
    pub(super) fn flush_line(&mut self) {
        if self.current.is_empty() {
            return;
        }
        let mut spans = std::mem::take(&mut self.current);
        if self.item_prefix.is_none() && self.extract_callout_header(&mut spans) && spans.is_empty()
        {
            return;
        }
        let q_spans = self.quote_prefix_spans();
        let q_w = self.quote_width();
        let avail = usize::from(self.width).saturating_sub(q_w).max(1);
        let item = self.item_prefix.as_mut();
        if let Some(prefix) = item {
            let first_emitted = prefix.emitted;
            prefix.emitted = true;
            let indent = prefix.indent.clone();
            let marker = prefix.marker.clone();
            let marker_style = prefix.marker_style;
            let hang = prefix.hanging;
            let text_override = prefix.task_done.map(|done| {
                if done {
                    self.palette.muted
                } else {
                    self.palette.text
                }
            });
            if avail <= hang {
                // Viewport is narrower than the list prefix: wrap prefix + body together cleanly.
                let mut combined = q_spans;
                if !first_emitted {
                    if !indent.is_empty() {
                        combined.push(Span::styled(indent, self.palette.normal()));
                    }
                    combined.push(Span::styled(marker, marker_style));
                }
                for mut span in spans {
                    if let Some(fg) = text_override {
                        span.style = span.style.fg(fg);
                    }
                    combined.push(span);
                }
                self.rows.extend(wrapping::prose(
                    vec![Line::from(combined)],
                    self.width.max(1),
                ));
                return;
            }
            let body_w = (avail - hang).max(1) as u16;
            let wrapped = wrapping::prose(vec![Line::from(spans)], body_w);
            let cont = " ".repeat(hang);
            for (idx, mut row) in wrapped.into_iter().enumerate() {
                if let Some(fg) = text_override {
                    for s in &mut row.spans {
                        s.style = s.style.fg(fg);
                    }
                }
                let mut out = q_spans.clone();
                if idx == 0 && !first_emitted {
                    if !indent.is_empty() {
                        out.push(Span::styled(indent.clone(), self.palette.normal()));
                    }
                    out.push(Span::styled(marker.clone(), marker_style));
                } else {
                    out.push(Span::styled(cont.clone(), self.palette.normal()));
                }
                out.extend(row.spans);
                self.rows.push(Line::from(out));
            }
            return;
        }
        let wrapped = wrapping::prose(vec![Line::from(spans)], avail as u16);
        for row in wrapped {
            if q_spans.is_empty() {
                self.rows.push(row);
            } else {
                let mut out = q_spans.clone();
                out.extend(row.spans);
                self.rows.push(Line::from(out));
            }
        }
    }

    pub(super) fn start_list_item(&mut self) {
        self.flush_line();
        let depth = self.list_stack.len().saturating_sub(1);
        let (indent, marker) = match self.list_stack.last_mut() {
            Some(ListKind::Ordered(n)) => {
                let current = *n;
                *n = n.saturating_add(1);
                let indent = " ".repeat(2 + depth * 3);
                let marker = if depth == 0 {
                    format!("{current}. ")
                } else {
                    let ch = char::from(b'a' + ((current.saturating_sub(1)) % 26) as u8);
                    format!("{ch}. ")
                };
                (indent, marker)
            }
            _ => {
                let indent = " ".repeat(2 + depth * 2);
                let glyph = match depth {
                    0 => "• ",
                    1 => "◦ ",
                    _ => "▪ ",
                };
                (indent, glyph.to_owned())
            }
        };
        let hanging = indent.width() + marker.width();
        self.item_prefix = Some(ItemPrefix {
            indent,
            marker,
            marker_style: self.palette.normal().fg(self.palette.muted),
            hanging,
            emitted: false,
            task_done: None,
        });
    }

    pub(super) fn start_paragraph(&mut self) {
        let first_in_item = self.item_prefix.as_ref().is_some_and(|p| !p.emitted);
        let has_prev = self.rows.last().is_some_and(|row| {
            row.width() > 0 && !is_quote_only_blank(row, self.quote_stack.len())
        });
        if !first_in_item || has_prev {
            let gap = self.rows.last().map_or(self.leading_gap, |row| {
                row.width() > 0 && !is_quote_only_blank(row, self.quote_stack.len())
            });
            if gap {
                self.rows.push(self.quote_blank_line());
            }
        }
    }

    pub(super) fn push_task_marker(&mut self, done: bool) {
        if let Some(prefix) = &mut self.item_prefix {
            if done {
                prefix.marker = "✓ ".into();
                prefix.marker_style = self.palette.normal().fg(self.palette.good);
            } else {
                prefix.marker = "○ ".into();
                prefix.marker_style = self.palette.normal().fg(self.palette.faint());
            }
            prefix.hanging = prefix.indent.width() + prefix.marker.width();
            prefix.task_done = Some(done);
        } else {
            let (glyph, color) = if done {
                ("✓ ", self.palette.good)
            } else {
                ("○ ", self.palette.faint())
            };
            self.push_span(Span::styled(glyph, self.palette.normal().fg(color)));
        }
    }

    fn extract_callout_header(&mut self, spans: &mut Vec<Span<'static>>) -> bool {
        let Some(frame) = self.quote_stack.last_mut() else {
            return false;
        };
        if frame.checked_callout {
            return false;
        }
        frame.checked_callout = true;
        let full: String = spans.iter().map(|s| s.content.as_ref()).collect();
        let trimmed = full.trim_start();
        let markers = [
            ("[!NOTE]", QuoteKind::Note, "Note", self.palette.text),
            ("[!TIP]", QuoteKind::Note, "Tip", self.palette.text),
            (
                "[!IMPORTANT]",
                QuoteKind::Note,
                "Important",
                self.palette.text,
            ),
            (
                "[!WARNING]",
                QuoteKind::Warning,
                "Warning",
                self.palette.amber(),
            ),
            ("[!CAUTION]", QuoteKind::Danger, "Caution", self.palette.bad),
            ("[!DANGER]", QuoteKind::Danger, "Danger", self.palette.bad),
        ];
        let matched = markers.into_iter().find_map(|(tag, kind, label, color)| {
            let rest = trimmed.strip_prefix(tag)?;
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                Some((kind, label, color, rest.trim_start().to_owned()))
            } else {
                None
            }
        });
        let Some((kind, label, color, remainder)) = matched else {
            return false;
        };
        frame.kind = kind;
        let mut out = self.quote_prefix_spans();
        out.push(Span::styled(
            label.to_owned(),
            self.palette.normal().fg(color).add_modifier(Modifier::BOLD),
        ));
        self.rows
            .extend(wrap(vec![Line::from(out)], self.width.max(1)));
        spans.clear();
        if !remainder.is_empty() {
            spans.push(Span::styled(
                remainder,
                self.palette.normal().fg(self.palette.muted),
            ));
        }
        true
    }

    pub(super) fn push_text_with_urls(&mut self, text: &str, style: Style) {
        if style.add_modifier.contains(Modifier::UNDERLINED)
            || (!text.contains("http://") && !text.contains("https://"))
        {
            self.push_span(Span::styled(text.to_owned(), style));
            return;
        }
        let mut rest = text;
        while let Some(pos) = rest.find("https://").or_else(|| rest.find("http://")) {
            let pos = match (rest.find("https://"), rest.find("http://")) {
                (Some(a), Some(b)) => a.min(b),
                _ => pos,
            };
            if pos > 0 {
                self.push_span(Span::styled(rest[..pos].to_owned(), style));
            }
            let after = &rest[pos..];
            let end = after
                .find(|ch: char| ch.is_whitespace() || matches!(ch, ')' | ']' | '>' | '"' | '\''))
                .unwrap_or(after.len());
            let mut url = &after[..end];
            while let Some(trimmed) = url.strip_suffix(['.', ',', ';', ':', '!', '?']) {
                url = trimmed;
            }
            let url_len = url.len();
            if url_len > 0 {
                self.push_span(Span::styled(
                    url.to_owned(),
                    style
                        .fg(self.palette.text)
                        .add_modifier(Modifier::UNDERLINED),
                ));
            }
            rest = &after[url_len..];
        }
        if !rest.is_empty() {
            self.push_span(Span::styled(rest.to_owned(), style));
        }
    }
}

fn is_quote_only_blank(row: &Line<'static>, quote_depth: usize) -> bool {
    if quote_depth == 0 {
        return row.width() == 0;
    }
    row.width() <= quote_depth * 2 && row.spans.iter().all(|s| s.content == "│ ")
}
