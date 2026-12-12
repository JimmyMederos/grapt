//! Retained diff source, per-file folds and width-independent layout bounds.
//! Diff gutters and theme fills for the retained transcript.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/
use super::*;
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

mod contrast;

const PREVIEW_EDIT: usize = 5;
const PREVIEW_WRITE: usize = 3;
const FILES: usize = 64;
const EXPANDED: usize = 512;

pub(super) struct Diff {
    lines: Vec<(Range<usize>, Mark)>,
    files: Vec<File>,
    failed: bool,
    error_reason: Option<String>,
    truncated: usize,
}

struct File {
    key: String,
    header: usize,
    body: Range<usize>,
    is_write: bool,
    expanded: bool,
}

struct ParsedHeader<'a> {
    verb: &'static str,
    path: &'a str,
    added: Option<&'a str>,
    removed: Option<&'a str>,
    failed: bool,
}

fn parse_header(heading: &str, slice_failed: bool) -> ParsedHeader<'_> {
    let failed = slice_failed || heading.contains("not applied");
    let (raw_path, counts_part) = heading
        .rsplit_once(" · Added ")
        .map_or((heading, ""), |(path, counts)| (path, counts));
    let (verb, path) = if let Some(rest) = raw_path.strip_prefix("write ") {
        ("Write", rest)
    } else if let Some(rest) = raw_path.strip_prefix("apply_patch ") {
        ("Edit", rest)
    } else if let Some(rest) = raw_path.strip_prefix("patch ") {
        ("Edit", rest)
    } else if let Some(rest) = raw_path.strip_prefix("edit ") {
        ("Edit", rest)
    } else {
        ("Edit", raw_path)
    };
    let counts_clean = counts_part.split(" · ").next().unwrap_or(counts_part);
    let (added, removed) = counts_clean
        .split_once(" lines, removed ")
        .map(|(a, r)| (Some(a.trim()), r.strip_suffix(" lines").map(str::trim)))
        .unwrap_or((None, None));
    let path = if failed {
        [
            " (requested change; applied diff unavailable)",
            " (applied diff unavailable; requested change)",
            " (requested content; preimage unavailable)",
        ]
        .into_iter()
        .find_map(|suffix| path.strip_suffix(suffix))
        .unwrap_or(path)
    } else {
        path
    };
    ParsedHeader {
        verb,
        path,
        added: added.filter(|v| !v.is_empty() && *v != "?"),
        removed: removed.filter(|v| !v.is_empty() && *v != "?"),
        failed,
    }
}

impl Diff {
    pub(super) fn new(slice: &Slice, previous: Option<&Self>) -> Option<Self> {
        if slice.kind != SliceKind::Tool || !slice.marks.contains(&Mark::Header) {
            return None;
        }
        let mut offset = 0;
        let lines: Vec<_> = slice
            .text
            .split('\n')
            .zip(&slice.marks)
            .map(|(text, mark)| {
                let start = offset;
                offset += text.len() + 1;
                (start..start + text.len(), *mark)
            })
            .collect();
        let failed = slice.tool_phase == Some(ToolPhase::Error)
            || lines
                .iter()
                .any(|(r, m)| *m == Mark::Header && slice.text[r.clone()].contains("not applied"));
        let mut error_reason = if failed {
            slice
                .tool_summary
                .as_ref()
                .and_then(|tool| tool.error.as_deref())
                .and_then(|err| err.lines().next())
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        let mut effective_len = lines.len();
        if failed && effective_len > 0 {
            if let Some((range, Mark::Plain)) = lines.last() {
                let last = &slice.text[range.clone()];
                if let Some(rest) = last.strip_prefix("  error ") {
                    if error_reason.is_none() {
                        let cleaned = rest.split_once(": ").map_or(rest, |(_, msg)| msg).trim();
                        if !cleaned.is_empty() {
                            error_reason = Some(cleaned.to_owned());
                        }
                    }
                    effective_len -= 1;
                }
            }
        }
        let headers: Vec<_> = lines[..effective_len]
            .iter()
            .enumerate()
            .filter_map(|(i, (_, mark))| (*mark == Mark::Header).then_some(i))
            .take(FILES)
            .collect();
        let files = headers
            .iter()
            .enumerate()
            .map(|(i, &header)| {
                let heading = &slice.text[lines[header].0.clone()];
                let key = heading
                    .rsplit_once(" · Added ")
                    .map_or(heading, |(path, _)| path)
                    .to_owned();
                let is_write = heading.starts_with("write ");
                let expanded = previous
                    .and_then(|old| old.files.iter().find(|f| f.key == key))
                    .is_some_and(|file| file.expanded);
                File {
                    key,
                    header,
                    body: header + 1..headers.get(i + 1).copied().unwrap_or(effective_len),
                    is_write,
                    expanded,
                }
            })
            .collect();
        Some(Self {
            lines,
            files,
            failed,
            error_reason,
            truncated: slice.truncated_bytes,
        })
    }

    fn preview_limit(file: &File) -> usize {
        if file.is_write {
            PREVIEW_WRITE
        } else {
            PREVIEW_EDIT
        }
    }

    fn count(&self, file: &File) -> usize {
        if self.failed && !file.expanded {
            return 0;
        }
        file.body.len().min(if file.expanded {
            EXPANDED
        } else {
            Self::preview_limit(file)
        })
    }

    fn fold(&self, file: &File) -> bool {
        if self.failed {
            !file.body.is_empty()
        } else {
            file.body.len() > Self::preview_limit(file)
        }
    }

    fn file_rows_count(&self, file: &File) -> usize {
        1 + usize::from(self.failed) + self.count(file) + usize::from(self.fold(file))
    }

    pub(super) fn height(&self) -> usize {
        self.files
            .iter()
            .map(|f| self.file_rows_count(f))
            .sum::<usize>()
            + self.files.len().saturating_sub(1)
            + 1
            + usize::from(self.truncated > 0)
    }

    pub(super) fn target(&self, row: usize) -> Option<usize> {
        let mut start = 0;
        for (i, file) in self.files.iter().enumerate() {
            let fold = start + 1 + usize::from(self.failed) + self.count(file);
            if (row == start || row == fold) && self.fold(file) {
                return Some(i);
            }
            start = fold + usize::from(self.fold(file)) + usize::from(i + 1 < self.files.len());
        }
        None
    }

    pub(super) fn expanded(&self) -> Vec<String> {
        self.files
            .iter()
            .filter(|f| f.expanded)
            .map(|f| f.key.clone())
            .collect()
    }

    pub(super) fn restore(&mut self, files: &[String]) {
        for file in &mut self.files {
            file.expanded = files.contains(&file.key);
        }
    }

    pub(super) fn toggle(&mut self, file: usize) {
        if let Some(file) = self.files.get_mut(file) {
            file.expanded = !file.expanded;
        }
    }

    fn rows(
        &self,
        source: &str,
        width: u16,
        palette: Palette,
        focused: Option<usize>,
        renderer: &Markdown,
    ) -> Vec<Line<'static>> {
        let mut rows = Vec::with_capacity(self.height());
        let diff_inner_w = width.saturating_sub(4).max(1);
        for (i, file) in self.files.iter().enumerate() {
            let heading = &source[self.lines[file.header].0.clone()];
            let parsed = parse_header(heading, self.failed);
            rows.push(format_diff_header(
                &parsed,
                width,
                palette,
                focused == Some(i),
            ));
            if self.failed {
                let reason = self
                    .error_reason
                    .as_deref()
                    .unwrap_or("Edit was not applied. Inspect the file for partial changes.");
                rows.push(Line::from(vec![
                    Span::styled("  │ ", palette.normal().fg(palette.faint())),
                    Span::styled(
                        tool_groups::fit(reason, diff_inner_w),
                        palette.normal().fg(palette.bad),
                    ),
                ]));
            }
            let shown_count = self.count(file);
            if shown_count > 0 {
                let language = parsed.path.rsplit('.').next().unwrap_or("");
                let code_lines: Vec<String> = self.lines[file.body.clone()]
                    .iter()
                    .take(shown_count)
                    .map(|(range, _)| split_gutter(&source[range.clone()]).2.to_owned())
                    .collect();
                let code_blob = code_lines.join("\n");
                let syntax =
                    if code_lines.len() <= 128 && code_blob.len() <= 8192 && language.len() <= 12 {
                        renderer.syntax(language, &code_blob, palette)
                    } else {
                        None
                    };
                for (row, (range, mark)) in self.lines[file.body.clone()]
                    .iter()
                    .take(shown_count)
                    .enumerate()
                {
                    rows.push(diff_line(
                        &source[range.clone()],
                        width,
                        palette,
                        mark,
                        syntax.as_ref().and_then(|lines| lines.get(row)),
                    ));
                }
            }
            if self.fold(file) {
                let text = if self.failed && !file.expanded {
                    "  ctrl+o to see the attempted edit".to_owned()
                } else if file.expanded {
                    if file.body.len() > EXPANDED {
                        format!(
                            "  … {} lines beyond display limit · ctrl+o to collapse",
                            file.body.len() - EXPANDED
                        )
                    } else {
                        "  ▴ ctrl+o to collapse".into()
                    }
                } else {
                    format!(
                        "  … {} more lines · ctrl+o to show",
                        file.body.len().saturating_sub(shown_count)
                    )
                };
                rows.push(Line::styled(
                    tool_groups::fit(&text, width),
                    palette.normal().fg(palette.faint()),
                ));
            }
            if i + 1 < self.files.len() {
                rows.push(Line::default());
            }
        }
        if self.truncated > 0 {
            rows.push(Line::styled(
                format!("[{} source bytes omitted]", self.truncated),
                palette.normal().fg(palette.bad),
            ));
        }
        rows.push(Line::default());
        rows
    }
}

fn format_diff_header(
    parsed: &ParsedHeader<'_>,
    width: u16,
    palette: Palette,
    focused: bool,
) -> Line<'static> {
    let limit = usize::from(width);
    let mut dot_style = palette.normal().fg(if parsed.failed {
        palette.bad
    } else {
        palette.faint()
    });
    let mut verb_style = palette
        .normal()
        .fg(palette.text)
        .add_modifier(Modifier::BOLD);
    let mut path_style = palette.normal().fg(palette.muted);
    if focused {
        dot_style = dot_style.add_modifier(Modifier::UNDERLINED);
        verb_style = verb_style.add_modifier(Modifier::UNDERLINED);
        path_style = path_style.add_modifier(Modifier::UNDERLINED);
    }
    let mut tail_spans: Vec<(String, ratatui::style::Style)> = Vec::new();
    if parsed.failed {
        tail_spans.push(("  not applied".into(), palette.normal().fg(palette.bad)));
    } else {
        if let Some(added) = parsed.added {
            tail_spans.push((format!("  +{added}"), palette.normal().fg(palette.good)));
        }
        if let Some(removed) = parsed
            .removed
            .filter(|r| *r != "0" || parsed.verb == "Edit")
        {
            let prefix = if tail_spans.is_empty() {
                "  −"
            } else {
                " −"
            };
            tail_spans.push((
                format!("{prefix}{removed}"),
                palette.normal().fg(palette.bad),
            ));
        }
    }
    let tail_w: usize = tail_spans.iter().map(|(t, _)| t.width()).sum();
    let head_w = 2 + parsed.verb.width() + 1;
    let path_budget = limit.saturating_sub(head_w + tail_w);
    let mut spans = vec![
        Span::styled("● ", dot_style),
        Span::styled(parsed.verb.to_owned(), verb_style),
    ];
    if path_budget > 0 && !parsed.path.is_empty() {
        spans.push(Span::styled(" ", path_style));
        let path_fit = shorten_path_left(parsed.path, path_budget);
        spans.push(Span::styled(path_fit, path_style));
    }
    let used: usize = spans.iter().map(|s| s.content.width()).sum();
    if used + tail_w <= limit {
        for (text, style) in tail_spans {
            spans.push(Span::styled(text, style));
        }
    }
    Line::from(spans)
}

fn shorten_path_left(path: &str, max_width: usize) -> String {
    if path.width() <= max_width {
        return path.to_owned();
    }
    if max_width <= 1 {
        return tool_groups::fit(path, max_width as u16);
    }
    format!("…{}", grapt_client::cells::tail(path, max_width - 1))
}

/// Split `{old} {new} {sign}{code}` into `(numbers_prefix, sign, code)`.
fn split_gutter(source: &str) -> (&str, Option<char>, &str) {
    let bytes = source.as_bytes();
    let mut idx = 0;
    let mut saw_digit_or_q = false;
    while idx < bytes.len()
        && (bytes[idx] == b' ' || bytes[idx].is_ascii_digit() || bytes[idx] == b'?')
    {
        if bytes[idx].is_ascii_digit() || bytes[idx] == b'?' {
            saw_digit_or_q = true;
        }
        idx += 1;
    }
    if saw_digit_or_q && idx < bytes.len() && matches!(bytes[idx], b'+' | b'-') {
        return (
            &source[..idx],
            Some(char::from(bytes[idx])),
            &source[idx + 1..],
        );
    }
    if saw_digit_or_q && idx > 0 && idx <= bytes.len() {
        // Context lines have two columns of numbers plus two spaces before the code.
        return (&source[..idx], None, &source[idx..]);
    }
    ("", None, source)
}

fn diff_line(
    source: &str,
    width: u16,
    palette: Palette,
    mark: &Mark,
    highlight: Option<&Line<'static>>,
) -> Line<'static> {
    let total = usize::from(width);
    if total == 0 {
        return Line::default();
    }
    let (background, default_fg) = match mark {
        Mark::Insert => (palette.diff_add_bg(), palette.text),
        Mark::Delete => (palette.diff_del_bg(), palette.text),
        Mark::Gap | Mark::Plain => (palette.background, palette.faint()),
        _ => (palette.background, palette.muted),
    };
    let rail = if total >= 4 { "  │ " } else { "" };
    let rail_w = rail.width();
    let mut spans = Vec::new();
    if !rail.is_empty() {
        spans.push(Span::styled(rail, palette.normal().fg(palette.faint())));
    }
    let inner_budget = total.saturating_sub(rail_w);
    if inner_budget == 0 {
        return Line::from(spans);
    }
    let (nums, sign, code) = split_gutter(source);
    let mut used = 0usize;
    if !nums.is_empty() && used < inner_budget {
        let cut = grapt_client::cells::cut(nums, inner_budget.saturating_sub(used));
        used += cut.width();
        spans.push(Span::styled(
            cut,
            palette.normal().fg(palette.faint()).bg(background),
        ));
    }
    if let Some(sign_ch) = sign {
        if used < inner_budget {
            let sign_color = match mark {
                Mark::Insert => palette.good,
                Mark::Delete => palette.bad,
                _ => palette.muted,
            };
            used += 1;
            spans.push(Span::styled(
                sign_ch.to_string(),
                palette
                    .normal()
                    .fg(sign_color)
                    .bg(background)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }
    let code_budget = inner_budget.saturating_sub(used);
    if code_budget > 0 {
        if let Some(hl) = highlight.filter(|_| matches!(mark, Mark::Insert | Mark::Delete)) {
            let mut rem = code_budget;
            for span in &hl.spans {
                if rem == 0 {
                    break;
                }
                let piece = grapt_client::cells::cut(span.content.as_ref(), rem);
                let w = piece.width();
                if w == 0 {
                    continue;
                }
                rem = rem.saturating_sub(w);
                used += w;
                let fg = contrast::foreground(span.style.fg.unwrap_or(default_fg), background);
                spans.push(Span::styled(
                    piece,
                    span.style
                        .fg(fg)
                        .bg(background)
                        .remove_modifier(Modifier::DIM),
                ));
            }
        } else {
            let piece = tool_groups::fit(code, code_budget as u16);
            used += piece.width();
            let fg = contrast::foreground(default_fg, background);
            spans.push(Span::styled(piece, palette.normal().fg(fg).bg(background)));
        }
    }
    if matches!(mark, Mark::Insert | Mark::Delete) {
        let pad = inner_budget.saturating_sub(used);
        if pad > 0 {
            spans.push(Span::styled(
                " ".repeat(pad),
                palette.normal().bg(background),
            ));
        }
    }
    Line::from(spans)
}

impl Transcript {
    pub(super) fn inline_diff(&mut self, index: usize, width: u16, palette: Palette) -> bool {
        let Some(diff) = &self.cells[index].diff else {
            return false;
        };
        let focused = match self.tool_focus {
            Some(disclosure::Focus::Diff(cell, file)) if cell == index => Some(file),
            _ => None,
        };
        let rendered = diff.rows(
            &self.cells[index].slice.text,
            width,
            palette,
            focused,
            &self.renderer,
        );
        self.paint_epoch = self.paint_epoch.saturating_add(1);
        let height = rendered.len();
        let cell = &mut self.cells[index];
        cell.cache = Some(CachedOutput {
            width,
            theme: palette.light,
            rendered,
            row_epochs: vec![self.paint_epoch; height],
            source_end: cell.shown,
            markdown: None,
        });
        cell.height = Some((width, height));
        self.remember_cache(index);
        true
    }

    pub(super) fn toggle_diff(&mut self, index: usize, file: usize) {
        self.pin_disclosure();
        if let Some(cell) = self.cells.get_mut(index) {
            if let Some(diff) = &mut cell.diff {
                diff.toggle(file);
                cell.cache = None;
                cell.height = None;
                self.revision = self.revision.saturating_add(1);
            }
        }
    }
}
