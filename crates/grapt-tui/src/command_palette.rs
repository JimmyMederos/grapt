//! Sheet 8 centered `Ctrl+P` Palette: grouped real Grapt commands, pink `>` search,
//! bold query-match highlights, right-aligned real shortcuts, and full-width selection.
use crate::{
    action_spec::{self as actions, Action},
    transcript::{markdown::literal, palette::Palette},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use grapt_client::cells::{cells, cut};
use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Action(Action),
    Command(String),
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub group: &'static str,
    pub title: String,
    pub detail: String,
    pub shortcut: Option<String>,
    pub target: Target,
    pub disabled: Option<&'static str>,
}

pub struct Sources<'a, C> {
    pub bindings: &'a crate::keybindings::Bindings,
    pub pins: &'a crate::sessions::Pins,
    pub has_draft: bool,
    pub commands: C,
    pub unavailable: &'a dyn Fn(Action) -> Option<&'static str>,
}

#[derive(Default)]
pub struct Picker {
    query: String,
    cursor: usize,
    offset: usize,
    page: usize,
}

pub fn entries<'a>(
    sources: Sources<'a, impl Iterator<Item = (&'a str, &'a str)>>,
    query: &str,
) -> Vec<Entry> {
    let Sources {
        bindings,
        pins,
        has_draft,
        commands,
        unavailable,
    } = sources;
    let mut rows: Vec<_> = actions::SPECS
        .iter()
        .filter(|s| {
            s.action != Action::Palette
                && !matches!(s.action, Action::SessionSlot(slot) if pins.slot(slot).is_none())
        })
        .map(|s| Entry {
            group: actions::group(s.action),
            title: s.title.into(),
            detail: actions::names(s),
            shortcut: bindings.shortcut(s.action).map(|k| k.to_lowercase()),
            target: Target::Action(s.action),
            disabled: unavailable(s.action),
        })
        .collect();
    let mut names = std::collections::BTreeSet::new();
    for (name, description) in crate::slash::BUILTINS.iter().copied().chain(commands) {
        if actions::SPECS.iter().any(|spec| spec.slash == Some(name))
            || actions::slash(&format!("/{name}")).is_some()
            || name == "clear"
            || !names.insert(name)
        {
            continue;
        }
        rows.push(Entry {
            group: "Commands",
            title: format!("/{name}"),
            detail: description.into(),
            shortcut: None,
            target: Target::Command(format!("/{name} ")),
            disabled: has_draft.then_some("Keep or clear the current draft first"),
        });
        if rows.len() >= 256 {
            break;
        }
    }
    let query = query.trim().to_lowercase();
    rows.into_iter()
        .filter(|row| {
            let text = format!(
                "{} {} {} {}",
                row.group,
                row.title,
                row.detail,
                row.shortcut.as_deref().unwrap_or("")
            )
            .to_lowercase();
            query.split_whitespace().all(|word| text.contains(word))
        })
        .collect()
}

impl Picker {
    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn paste(&mut self, text: &str) {
        if self.query.len().saturating_add(text.len()) <= 256 {
            self.query.extend(text.chars().filter(|c| !c.is_control()));
            self.cursor = 0;
            self.offset = 0;
        }
    }

    pub fn key(&mut self, key: KeyEvent, rows: &[Entry]) -> Option<Target> {
        self.cursor = self.cursor.min(rows.len().saturating_sub(1));
        match key.code {
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => self.cursor = (self.cursor + 1).min(rows.len().saturating_sub(1)),
            KeyCode::PageUp => self.cursor = self.cursor.saturating_sub(self.page.max(1)),
            KeyCode::PageDown => {
                self.cursor = (self.cursor + self.page.max(1)).min(rows.len().saturating_sub(1))
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = rows.len().saturating_sub(1),
            KeyCode::Enter => {
                return rows
                    .get(self.cursor)
                    .filter(|r| r.disabled.is_none())
                    .map(|r| r.target.clone())
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.cursor = 0;
                self.offset = 0;
            }
            KeyCode::Char(ch)
                if !ch.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.paste(&ch.to_string())
            }
            _ => {}
        }
        None
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        rows: &[Entry],
        _bindings: &crate::keybindings::Bindings,
        p: Palette,
    ) {
        self.cursor = self.cursor.min(rows.len().saturating_sub(1));
        frame.render_widget(Clear, area);
        let panel_style = p.normal().bg(p.panel);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(p.rule()).bg(p.panel))
            .style(panel_style);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width < 10 || inner.height < 4 {
            return;
        }
        let w = usize::from(inner.width);
        let header_lines = palette_header(&self.query, w, p);
        let list_cap = usize::from(inner.height).saturating_sub(4).max(1);
        self.page = list_cap;
        if self.cursor < self.offset {
            self.offset = self.cursor;
        }
        if self.cursor >= self.offset + self.page {
            self.offset = self.cursor.saturating_add(1).saturating_sub(self.page);
        }

        let mut lines = header_lines;
        let query_lower = self.query.trim().to_lowercase();
        let mut last_group: Option<&str> = None;
        for (i, row) in rows.iter().enumerate().skip(self.offset) {
            if lines.len() >= usize::from(inner.height).saturating_sub(1) {
                break;
            }
            if last_group != Some(row.group) {
                last_group = Some(row.group);
                lines.push(Line::from(vec![
                    Span::styled(" ", panel_style),
                    Span::styled(row.group, panel_style.fg(p.faint())),
                ]));
                if lines.len() >= usize::from(inner.height).saturating_sub(1) {
                    break;
                }
            }
            lines.push(palette_row(row, i == self.cursor, &query_lower, w, p));
        }
        if rows.is_empty() {
            lines.push(Line::from(vec![Span::styled(
                "  No matching commands",
                panel_style.fg(p.muted),
            )]));
        }
        if let Some(reason) = rows.get(self.cursor).and_then(|r| r.disabled) {
            lines.push(Line::from(vec![Span::styled(
                format!("  {}", cut(reason, w.saturating_sub(2))),
                panel_style.fg(p.muted),
            )]));
        }
        frame.render_widget(Paragraph::new(lines).style(panel_style), inner);
    }
}

fn palette_header(query: &str, w: usize, p: Palette) -> Vec<Line<'static>> {
    let panel = p.normal().bg(p.panel);
    let right = "esc close ";
    let pad = w.saturating_sub(1 + cells("Palette") + cells(right));
    let title = Line::from(vec![
        Span::styled(" ", panel),
        Span::styled("Palette", panel.fg(p.text).add_modifier(Modifier::BOLD)),
        Span::styled(" ".repeat(pad), panel),
        Span::styled(right, panel.fg(p.faint())),
    ]);
    let q = literal(query);
    let search = Line::from(vec![
        Span::styled(" > ", panel.fg(p.accent).add_modifier(Modifier::BOLD)),
        Span::styled(cut(&q, w.saturating_sub(5)), panel.fg(p.text)),
        Span::styled("█", panel.fg(p.accent)),
    ]);
    vec![title, search]
}

fn palette_row(
    row: &Entry,
    selected: bool,
    query_lower: &str,
    w: usize,
    p: Palette,
) -> Line<'static> {
    let bg = if selected {
        p.normal().bg(p.selection())
    } else {
        p.normal().bg(p.panel)
    };
    let shortcut = row
        .shortcut
        .as_deref()
        .map(|k| format!("{k} "))
        .unwrap_or_default();
    let sc_w = cells(&shortcut);
    let mut spans = vec![if selected {
        Span::styled(" › ", bg.fg(p.accent))
    } else {
        Span::styled("   ", bg)
    }];
    let mut used = 3usize;

    let title_budget = w.saturating_sub(used + sc_w + 2).min(24);
    let title_clean = cut(&literal(&row.title), title_budget);
    let title_w = cells(&title_clean);
    spans.extend(highlight_match(
        &title_clean,
        query_lower,
        if row.disabled.is_some() {
            bg.fg(p.faint())
        } else if selected {
            bg.fg(p.text).add_modifier(Modifier::BOLD)
        } else {
            bg.fg(p.muted)
        },
        bg.fg(p.text).add_modifier(Modifier::BOLD),
    ));
    used += title_w;

    let detail_clean = literal(&row.detail);
    let detail_budget = w.saturating_sub(used + sc_w + 3);
    if !detail_clean.is_empty() && detail_budget >= 4 {
        let gap = 24usize.saturating_sub(title_w).clamp(2, 6);
        let gap = gap.min(w.saturating_sub(used + sc_w + 1));
        spans.push(Span::styled(" ".repeat(gap), bg));
        used += gap;
        let det_fit = cut(&detail_clean, w.saturating_sub(used + sc_w + 1));
        used += cells(&det_fit);
        spans.push(Span::styled(det_fit, bg.fg(p.faint())));
    }
    let pad = w.saturating_sub(used + sc_w);
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), bg));
    }
    if !shortcut.is_empty() {
        spans.push(Span::styled(shortcut, bg.fg(p.faint())));
    }
    Line::from(spans)
}

fn highlight_match(
    text: &str,
    query_lower: &str,
    base: Style,
    matched: Style,
) -> Vec<Span<'static>> {
    if query_lower.is_empty() {
        return vec![Span::styled(text.to_owned(), base)];
    }
    let lower = text.to_lowercase();
    if let Some(pos) = lower.find(query_lower) {
        let end = pos + query_lower.len();
        if text.is_char_boundary(pos) && text.is_char_boundary(end) {
            let mut out = Vec::new();
            if pos > 0 {
                out.push(Span::styled(text[..pos].to_owned(), base));
            }
            out.push(Span::styled(text[pos..end].to_owned(), matched));
            if end < text.len() {
                out.push(Span::styled(text[end..].to_owned(), base));
            }
            return out;
        }
    }
    vec![Span::styled(text.to_owned(), base)]
}

#[cfg(test)]
mod tests;
