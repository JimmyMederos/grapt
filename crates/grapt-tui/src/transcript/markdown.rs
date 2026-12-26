//! Markdown/highlight rows are cached by the viewport, never by domain owners.
//! Paragraph separation.
//! Apache-2.0, Copyright 2025 OpenAI.
use crate::transcript::palette::Palette;
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::{borrow::Cow, cell::RefCell};
use unicode_width::UnicodeWidthStr;

mod blocks;
mod fence;
mod incremental;
mod list;
mod paragraph;
#[cfg(test)]
mod spacing_tests;
mod table;
mod wrapping;
pub use incremental::Incremental;
pub use wrapping::literal as wrap;

use table::TableState;

struct Parsed {
    lines: Vec<Line<'static>>,
    stable_source: usize,
    stable_rows: usize,
    global: bool,
}

#[derive(Default)]
struct BlockBoundary {
    depth: usize,
    source: usize,
    row: usize,
    global: bool,
}

impl BlockBoundary {
    fn observe(&mut self, event: &Event<'_>, text: &str, start: usize, output: &EventRows) {
        match event {
            Event::Start(_) => {
                if self.depth == 0 {
                    // Pending output (for example a header-only table)
                    // cannot be assigned to a retained row prefix yet.
                    self.global |= !output.current.is_empty() || output.table.is_some();
                    // Content ranges can omit indentation. Restart at the
                    // lexical line boundary so its block syntax survives.
                    self.source = text[..start].rfind('\n').map_or(0, |newline| newline + 1);
                    self.row = output.rows.len();
                }
                self.depth += 1;
            }
            Event::End(_) => self.depth = self.depth.saturating_sub(1),
            Event::Rule if self.depth == 0 => {
                self.global |= !output.current.is_empty();
                self.source = text[..start].rfind('\n').map_or(0, |newline| newline + 1);
                self.row = output.rows.len();
            }
            Event::Html(_) | Event::InlineHtml(_) => self.global = true,
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
enum ListKind {
    Unordered,
    Ordered(u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteKind {
    Plain,
    Note,
    Warning,
    Danger,
}

struct QuoteFrame {
    kind: QuoteKind,
    checked_callout: bool,
}

struct ItemPrefix {
    indent: String,
    marker: String,
    marker_style: Style,
    hanging: usize,
    emitted: bool,
    task_done: Option<bool>,
}

struct EventRows {
    rows: Vec<Line<'static>>,
    current: Vec<Span<'static>>,
    styles: Vec<Style>,
    code: Option<(String, String, bool)>,
    list_stack: Vec<ListKind>,
    item_prefix: Option<ItemPrefix>,
    quote_stack: Vec<QuoteFrame>,
    table: Option<TableState>,
    heading_level: Option<HeadingLevel>,
    width: u16,
    palette: Palette,
    highlight: bool,
    leading_gap: bool,
}

impl EventRows {
    fn ensure_gap(&mut self) {
        let gap = self
            .rows
            .last()
            .map_or(self.leading_gap, |row| row.width() > 0);
        if gap {
            self.rows.push(self.quote_blank_line());
        }
    }

    fn quote_blank_line(&self) -> Line<'static> {
        if self.quote_stack.is_empty() {
            Line::default()
        } else {
            Line::from(self.quote_prefix_spans())
        }
    }

    fn quote_prefix_spans(&self) -> Vec<Span<'static>> {
        if usize::from(self.width) <= self.quote_stack.len() * 2 {
            return Vec::new();
        }
        self.quote_stack
            .iter()
            .map(|frame| {
                let color = match frame.kind {
                    QuoteKind::Plain | QuoteKind::Note => self.palette.faint(),
                    QuoteKind::Warning => self.palette.amber(),
                    QuoteKind::Danger => self.palette.bad,
                };
                Span::styled("│ ", self.palette.normal().fg(color))
            })
            .collect()
    }

    fn quote_width(&self) -> usize {
        if usize::from(self.width) <= self.quote_stack.len() * 2 {
            0
        } else {
            self.quote_stack.len() * 2
        }
    }

    fn push_span(&mut self, span: Span<'static>) {
        if let Some(table) = &mut self.table {
            table.current_cell.push(span);
        } else {
            self.current.push(span);
        }
    }

    fn push(
        &mut self,
        renderer: &Markdown,
        event: Event<'_>,
        text: &str,
        range: std::ops::Range<usize>,
    ) {
        let style = self
            .styles
            .last()
            .copied()
            .unwrap_or_else(|| self.palette.normal());
        match event {
            Event::Start(tag) => self.start_tag(tag, text, range, style),
            Event::End(tag) => self.end_tag(renderer, tag),
            Event::Text(s) if self.code.is_some() => {
                if let Some((_, source, _)) = &mut self.code {
                    source.push_str(&s);
                }
            }
            Event::Text(s) => {
                let raw = s.into_string();
                self.push_text_with_urls(&raw, style);
            }
            Event::Html(s) | Event::InlineHtml(s) => {
                self.push_span(Span::styled(s.into_string(), style));
            }
            Event::Code(s) => {
                let code = format!(" {s} ");
                self.push_span(Span::styled(
                    code,
                    style.fg(self.palette.text).bg(self.palette.code_tint()),
                ));
            }
            Event::TaskListMarker(done) => self.push_task_marker(done),
            Event::SoftBreak => self.push_span(Span::styled(" ", style)),
            Event::HardBreak => self.flush_line(),
            Event::Rule => {
                self.flush_line();
                self.ensure_gap();
                self.rows.push(Line::styled(
                    "─".repeat(usize::from(self.width)),
                    self.palette.normal().fg(self.palette.faint()),
                ));
            }
            _ => {}
        }
    }

    fn start_tag(&mut self, tag: Tag<'_>, text: &str, range: std::ops::Range<usize>, style: Style) {
        match tag {
            Tag::CodeBlock(kind) => self.start_code_block(kind, text, range),
            Tag::BlockQuote => {
                self.flush_line();
                if self.quote_stack.is_empty() {
                    self.ensure_gap();
                }
                self.quote_stack.push(QuoteFrame {
                    kind: QuoteKind::Plain,
                    checked_callout: false,
                });
                self.styles.push(style.fg(self.palette.muted));
            }
            Tag::List(start) => {
                self.flush_line();
                if self.list_stack.is_empty() && self.quote_stack.is_empty() {
                    self.ensure_gap();
                }
                self.list_stack.push(match start {
                    Some(n) => ListKind::Ordered(n),
                    None => ListKind::Unordered,
                });
            }
            Tag::Item => self.start_list_item(),
            Tag::Paragraph => self.start_paragraph(),
            Tag::Heading { level, .. } => {
                self.flush_line();
                self.ensure_gap();
                self.heading_level = Some(level);
                let heading_style = match level {
                    HeadingLevel::H1 => style
                        .fg(self.palette.text)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                    HeadingLevel::H2 => style.fg(self.palette.text).add_modifier(Modifier::BOLD),
                    _ => style.fg(self.palette.slate()).add_modifier(Modifier::BOLD),
                };
                self.styles.push(heading_style);
            }
            Tag::Strong => self.styles.push(style.add_modifier(Modifier::BOLD)),
            Tag::Emphasis => self.styles.push(style.add_modifier(Modifier::ITALIC)),
            Tag::Strikethrough => self.styles.push(
                style
                    .fg(self.palette.muted)
                    .add_modifier(Modifier::CROSSED_OUT),
            ),
            Tag::Link { .. } => self.styles.push(
                style
                    .fg(self.palette.text)
                    .add_modifier(Modifier::UNDERLINED),
            ),
            Tag::Table(_) => {
                self.flush_line();
                self.ensure_gap();
                self.table = Some(TableState::default());
            }
            Tag::TableHead => {
                if let Some(table) = &mut self.table {
                    table.in_head = true;
                    table.current_row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.current_row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(table) = &mut self.table {
                    table.current_cell.clear();
                }
            }
            _ => {}
        }
    }

    fn end_tag(&mut self, renderer: &Markdown, tag: TagEnd) {
        match tag {
            TagEnd::CodeBlock => self.finish_code(renderer),
            TagEnd::BlockQuote => {
                self.flush_line();
                self.quote_stack.pop();
                self.styles.pop();
            }
            TagEnd::List(_) => {
                self.flush_line();
                self.list_stack.pop();
                self.item_prefix = None;
            }
            TagEnd::Item => {
                self.flush_line();
                self.item_prefix = None;
            }
            TagEnd::Paragraph => self.flush_line(),
            TagEnd::Heading(_) => {
                self.flush_line();
                self.styles.pop();
                self.heading_level = None;
            }
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link => {
                self.styles.pop();
            }
            TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    if !table.current_row.is_empty() {
                        table.header = std::mem::take(&mut table.current_row);
                    }
                    table.in_head = false;
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    if !table.current_row.is_empty() {
                        let row = std::mem::take(&mut table.current_row);
                        if table.in_head && table.header.is_empty() {
                            table.header = row;
                        } else {
                            table.rows.push(row);
                        }
                    }
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table {
                    let cell = std::mem::take(&mut table.current_cell);
                    table.current_row.push(cell);
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.render_table(table);
                }
            }
            _ => {}
        }
    }

    fn start_code_block(
        &mut self,
        kind: CodeBlockKind<'_>,
        text: &str,
        range: std::ops::Range<usize>,
    ) {
        self.flush_line();
        self.ensure_gap();
        let complete = !matches!(&kind, CodeBlockKind::Fenced(_))
            || text.get(range).is_some_and(fence::OpenFence::closed);
        let language = match kind {
            CodeBlockKind::Fenced(s) => s.split_whitespace().next().unwrap_or("").to_owned(),
            CodeBlockKind::Indented => String::new(),
        };
        self.code = Some((language, String::new(), complete));
    }

    fn finish_code(&mut self, renderer: &Markdown) {
        if let Some((language, source, complete)) = self.code.take() {
            let q_spans = self.quote_prefix_spans();
            let q_w = self.quote_width();
            let avail = self.width.saturating_sub(q_w as u16).max(1);
            let mut block_rows = Vec::new();
            renderer.code(
                &language,
                &source,
                avail,
                self.palette,
                &mut block_rows,
                self.highlight && complete,
            );
            for row in block_rows {
                if q_spans.is_empty() {
                    self.rows.push(row);
                } else {
                    let mut out = q_spans.clone();
                    out.extend(row.spans);
                    self.rows.push(Line::from(out));
                }
            }
        }
    }
}

pub(super) fn pad_code_rows(
    lines: Vec<Line<'static>>,
    width: u16,
    palette: Palette,
) -> Vec<Line<'static>> {
    let total = usize::from(width.max(1));
    let pad_left = usize::from(total >= 3);
    let inner = total.saturating_sub(pad_left * 2).max(1) as u16;
    let wrapped = wrap(lines, inner);
    let bg_style = palette.normal().bg(palette.panel);
    wrapped
        .into_iter()
        .map(|line| {
            let mut spans = Vec::with_capacity(line.spans.len() + 2);
            if pad_left > 0 {
                spans.push(Span::styled(" ", bg_style));
            }
            let mut used = pad_left;
            for mut span in line.spans {
                used += span.content.width();
                span.style = span.style.bg(palette.panel);
                spans.push(span);
            }
            let right_pad = total.saturating_sub(used);
            if right_pad > 0 {
                spans.push(Span::styled(" ".repeat(right_pad), bg_style));
            }
            Line::from(spans).style(bg_style)
        })
        .collect()
}

pub struct Markdown {
    highlighter: RefCell<crate::transcript::highlight::Highlighter>,
}

impl Default for Markdown {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Markdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Markdown").finish_non_exhaustive()
    }
}

/// `text` with tabs widened and control or direction-changing characters
/// spelled out; borrowed when it holds none, as nearly all text does.
pub fn literal(text: &str) -> Cow<'_, str> {
    let rewritten = |ch: char| {
        ch != '\n'
            && (ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    };
    let Some((clean, rest)) = text.find(rewritten).map(|at| text.split_at(at)) else {
        return Cow::Borrowed(text);
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(clean);
    for ch in rest.chars() {
        match ch {
            '\t' => out.push_str("    "),
            ch if rewritten(ch) => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{{{:x}}}", u32::from(ch));
            }
            ch => out.push(ch),
        }
    }
    Cow::Owned(out)
}

impl Markdown {
    /// Diff previews share the existing bounded, asynchronous syntax worker.
    pub(super) fn syntax(
        &self,
        language: &str,
        source: &str,
        palette: Palette,
    ) -> Option<Vec<Line<'static>>> {
        self.highlighter
            .borrow_mut()
            .rows(language, source, palette)
    }

    pub fn new() -> Self {
        Self {
            highlighter: RefCell::new(crate::transcript::highlight::Highlighter::default()),
        }
    }

    pub fn set_wake(&self, wake: std::sync::mpsc::SyncSender<()>) {
        self.highlighter.borrow_mut().set_wake(wake);
    }

    pub fn refresh(&self) -> Result<bool, crate::transcript::HighlightError> {
        self.highlighter.borrow_mut().refresh()
    }

    pub fn new_view(&self) {
        self.highlighter.borrow_mut().new_view();
    }

    #[cfg(test)]
    pub fn render(&self, text: &str, width: u16, palette: Palette) -> Vec<Line<'static>> {
        self.parse_blocks(text, width, palette, true, false).lines
    }

    /// Height metadata skips syntax highlighting and retains no painted rows.
    pub fn height(&self, text: &str, width: u16) -> usize {
        Incremental::height(self, text, width)
    }

    fn parse_blocks(
        &self,
        text: &str,
        width: u16,
        palette: Palette,
        highlight: bool,
        leading_gap: bool,
    ) -> Parsed {
        crate::transcript::profile::markdown(text.len(), highlight);
        let text = literal(text);
        let parser = Parser::new_ext(
            &text,
            Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
        );
        let mut boundary = BlockBoundary {
            global: parser.reference_definitions().iter().next().is_some(),
            ..BlockBoundary::default()
        };
        let mut output = EventRows {
            rows: Vec::new(),
            current: Vec::new(),
            styles: vec![palette.normal()],
            code: None,
            list_stack: Vec::new(),
            item_prefix: None,
            quote_stack: Vec::new(),
            table: None,
            heading_level: None,
            width,
            palette,
            highlight,
            leading_gap,
        };
        for (event, range) in parser.into_offset_iter() {
            boundary.observe(&event, &text, range.start, &output);
            output.push(self, event, &text, range);
        }
        output.finish_code(self);
        output.flush_line();
        if let Some(table) = output.table.take() {
            output.render_table(table);
        }
        Parsed {
            lines: output.rows,
            stable_source: boundary.source,
            stable_rows: boundary.row,
            global: boundary.global,
        }
    }

    fn code(
        &self,
        language: &str,
        source: &str,
        width: u16,
        palette: Palette,
        rows: &mut Vec<Line<'static>>,
        highlight: bool,
    ) {
        let mut code_rows = Vec::new();
        if !language.is_empty() {
            code_rows.push(Line::styled(
                language.to_owned(),
                palette.normal().fg(palette.muted).bg(palette.panel),
            ));
        }
        if !highlight || source.is_empty() {
            code_rows.extend(source.split_inclusive('\n').map(|line| {
                Line::styled(
                    line.trim_end_matches('\n').to_owned(),
                    palette.normal().bg(palette.panel),
                )
            }));
        } else {
            let colored = self
                .highlighter
                .borrow_mut()
                .rows(language, source, palette);
            code_rows.extend(
                colored.unwrap_or_else(|| crate::transcript::highlight::plain(source, palette)),
            );
        }
        rows.extend(pad_code_rows(code_rows, width, palette));
    }
}
