//! Markdown/highlight rows are cached by the viewport, never by domain owners.
//! Paragraph separation.
//! Apache-2.0, Copyright 2025 OpenAI.
use crate::transcript::palette::Palette;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use std::cell::RefCell;

mod fence;
mod incremental;
mod list;
mod paragraph;
#[cfg(test)]
mod spacing_tests;
mod wrapping;
pub use incremental::Incremental;
pub use wrapping::literal as wrap;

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
                    self.global |= !output.current.is_empty();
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

struct EventRows {
    rows: Vec<Line<'static>>,
    current: Vec<Span<'static>>,
    styles: Vec<ratatui::style::Style>,
    code: Option<(String, String, bool)>,
    width: u16,
    palette: Palette,
    highlight: bool,
    leading_gap: bool,
}

impl EventRows {
    fn push(
        &mut self,
        renderer: &Markdown,
        event: Event<'_>,
        text: &str,
        range: std::ops::Range<usize>,
    ) {
        let style = self.styles.last().copied().unwrap_or_default();
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                flush(&mut self.current, &mut self.rows, self.width);
                let complete = !matches!(&kind, CodeBlockKind::Fenced(_))
                    || text.get(range).is_some_and(fence::OpenFence::closed);
                let language = match kind {
                    CodeBlockKind::Fenced(s) => {
                        s.split_whitespace().next().unwrap_or("").to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((language, String::new(), complete));
            }
            Event::End(TagEnd::CodeBlock) => self.finish_code(renderer),
            Event::Text(s) if self.code.is_some() => {
                if let Some((_, source, _)) = &mut self.code {
                    source.push_str(&s);
                }
            }
            // A new paragraph starts after a
            // pending block separator. Keep that row in the mutable tail,
            // so suffix reparsing and height measurement see the same gap.
            Event::Start(Tag::Paragraph) => {
                let gap = self
                    .rows
                    .last()
                    .map_or(self.leading_gap, |row| row.width() > 0);
                if gap {
                    self.rows.push(Line::default());
                }
            }
            Event::Start(Tag::Heading { .. }) => {
                flush(&mut self.current, &mut self.rows, self.width);
                self.styles
                    .push(style.fg(self.palette.accent).add_modifier(Modifier::BOLD));
            }
            Event::Start(Tag::Strong) => self.styles.push(style.add_modifier(Modifier::BOLD)),
            Event::Start(Tag::Emphasis) => self.styles.push(style.add_modifier(Modifier::ITALIC)),
            Event::Start(Tag::Strikethrough) => {
                self.styles.push(style.add_modifier(Modifier::CROSSED_OUT))
            }
            Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough) => {
                self.styles.pop();
            }
            Event::End(TagEnd::Heading(_)) => {
                flush(&mut self.current, &mut self.rows, self.width);
                self.styles.pop();
            }
            Event::Start(Tag::Item) => {
                flush(&mut self.current, &mut self.rows, self.width);
                self.current
                    .push(Span::styled("  • ", style.fg(self.palette.accent)));
            }
            Event::End(TagEnd::Paragraph | TagEnd::Item) => {
                flush(&mut self.current, &mut self.rows, self.width)
            }
            Event::End(TagEnd::TableRow) => {
                if !self.current.is_empty() {
                    self.rows.extend(wrap(
                        vec![Line::from(std::mem::take(&mut self.current))],
                        self.width,
                    ));
                }
            }
            Event::End(TagEnd::TableCell) => self
                .current
                .push(Span::styled(" │ ", style.fg(self.palette.muted))),
            Event::Text(s) | Event::Html(s) | Event::InlineHtml(s) => {
                self.current.push(Span::styled(s.into_string(), style))
            }
            Event::Code(s) => self.current.push(Span::styled(
                s.into_string(),
                style.fg(self.palette.accent).bg(self.palette.panel),
            )),
            Event::SoftBreak => self.current.push(Span::raw(" ")),
            Event::HardBreak => flush(&mut self.current, &mut self.rows, self.width),
            Event::Rule => {
                flush(&mut self.current, &mut self.rows, self.width);
                self.rows.push(Line::styled(
                    "─".repeat(usize::from(self.width)),
                    style.fg(self.palette.muted),
                ));
            }
            Event::TaskListMarker(done) => {
                self.current
                    .push(Span::raw(if done { "[x] " } else { "[ ] " }))
            }
            _ => {}
        }
    }

    fn finish_code(&mut self, renderer: &Markdown) {
        if let Some((language, source, complete)) = self.code.take() {
            renderer.code(
                &language,
                &source,
                self.width,
                self.palette,
                &mut self.rows,
                self.highlight && complete,
            );
        }
    }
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

pub fn literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            ch if ch.is_control()
                || matches!(ch,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}') =>
            {
                use std::fmt::Write;
                let _ = write!(out, "\\u{{{:x}}}", u32::from(ch));
            }
            ch => out.push(ch),
        }
    }
    out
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
        flush(&mut output.current, &mut output.rows, width);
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
        let mut code_rows = vec![Line::styled(
            format!("  {language}"),
            palette.normal().fg(palette.muted).bg(palette.panel),
        )];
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
        rows.extend(wrap(code_rows, width));
    }
}

fn flush(current: &mut Vec<Span<'static>>, rows: &mut Vec<Line<'static>>, width: u16) {
    if !current.is_empty() {
        rows.extend(wrapping::prose(
            vec![Line::from(std::mem::take(current))],
            width,
        ));
    }
}
