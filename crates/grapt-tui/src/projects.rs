//! `/projects`: the StateEngine projects this machine has registered, to open
//! a session in one of them.
use crate::backend::stateengine::{ProjectRow, StateEngineSnapshot};
use crate::transcript::{markdown::literal, palette::Palette};
use crossterm::event::KeyCode;
use grapt_client::cells;
use ratatui::{
    layout::{Alignment, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph},
    Frame,
};

/// What choosing a project asks of the TUI.
#[derive(Debug, PartialEq, Eq)]
pub enum Choice {
    /// Open a new session rooted at this directory.
    Open { name: String, root: String },
    /// The workspace already belongs to it.
    Current(String),
    /// StateEngine could not say where it lives.
    Unrooted(String),
}

#[derive(Default)]
pub struct Picker {
    query: String,
    selected: usize,
    offset: usize,
}

fn display(text: &str) -> String {
    literal(text).replace('\n', " ")
}

impl Picker {
    fn entries<'a>(&self, snapshot: &'a StateEngineSnapshot) -> Vec<&'a ProjectRow> {
        let query = self.query.to_lowercase();
        snapshot
            .projects
            .iter()
            .filter(|row| {
                format!("{} {}", row.name, row.root.as_deref().unwrap_or_default())
                    .to_lowercase()
                    .contains(&query)
            })
            .collect()
    }

    /// What Enter on the selected row means.
    pub fn choose(&self, snapshot: &StateEngineSnapshot) -> Option<Choice> {
        let row = *self.entries(snapshot).get(self.selected)?;
        let current = snapshot.active_project.as_ref().map(|p| p.id.as_str());
        Some(match &row.root {
            _ if current == Some(row.id.as_str()) => Choice::Current(row.name.clone()),
            Some(root) => Choice::Open {
                name: row.name.clone(),
                root: root.clone(),
            },
            None => Choice::Unrooted(row.name.clone()),
        })
    }

    pub fn filtering(&self) -> bool {
        !self.query.is_empty()
    }

    pub fn insert(&mut self, text: &str) {
        if self.query.len().saturating_add(text.len()) <= 256 {
            self.query
                .extend(text.chars().filter(|ch| !ch.is_control()));
            self.selected = 0;
            self.offset = 0;
        }
    }

    pub fn key(&mut self, key: KeyCode, snapshot: &StateEngineSnapshot) {
        let last = self.entries(snapshot).len().saturating_sub(1);
        match key {
            KeyCode::Char(ch) => self.insert(&ch.to_string()),
            KeyCode::Backspace => {
                self.query.pop();
                self.selected = 0;
                self.offset = 0;
            }
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = self.selected.saturating_add(1).min(last),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = last,
            _ => {}
        }
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        snapshot: &StateEngineSnapshot,
        p: Palette,
    ) {
        frame.render_widget(Clear, area);
        let panel = p.normal().bg(p.panel);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(panel.fg(p.faint()))
            .title(Line::styled(
                " Projects ",
                panel.fg(p.text).add_modifier(Modifier::BOLD),
            ))
            .title(Line::styled(" esc close ", panel.fg(p.muted)).alignment(Alignment::Right))
            .style(panel);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let search = Line::from(vec![
            Span::styled(" > ", panel.fg(p.accent).add_modifier(Modifier::BOLD)),
            Span::styled(
                cells::tail(
                    &display(&self.query),
                    usize::from(inner.width.saturating_sub(3)),
                ),
                panel.fg(p.text),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(search).style(panel),
            Rect {
                height: inner.height.min(1),
                ..inner
            },
        );
        let list = Rect {
            y: inner.y.saturating_add(u16::from(inner.height > 0)),
            height: inner.height.saturating_sub(2),
            ..inner
        };
        let entries = self.entries(snapshot);
        let empty = if !snapshot.available {
            Some("StateEngine is not running; install se or run se up")
        } else if snapshot.projects.is_empty() {
            Some("No StateEngine projects registered; run se init in a project")
        } else if entries.is_empty() {
            Some("No matching projects")
        } else {
            None
        };
        if let Some(empty) = empty {
            frame.render_widget(Paragraph::new(empty).style(panel.fg(p.muted)), list);
        } else {
            let width = usize::from(list.width.saturating_sub(2));
            let name_col = entries
                .iter()
                .map(|row| cells::cells(&display(&row.name)))
                .max()
                .unwrap_or(0)
                .min(24);
            let current = snapshot.active_project.as_ref().map(|p| p.id.as_str());
            let items: Vec<ListItem<'_>> = entries
                .iter()
                .map(|row| project_item(row, current == Some(row.id.as_str()), name_col, width, p))
                .collect();
            let mut state = ListState::default()
                .with_offset(self.offset)
                .with_selected(Some(self.selected.min(entries.len().saturating_sub(1))));
            frame.render_stateful_widget(
                List::new(items)
                    .style(panel.fg(p.text))
                    .highlight_symbol("› ")
                    .highlight_style(p.normal().fg(p.text).bg(p.selection())),
                list,
                &mut state,
            );
            self.offset = state.offset();
        }
        if inner.height > 1 {
            frame.render_widget(
                Paragraph::new("↑↓ choose · type to filter · Enter open · Esc close")
                    .style(panel.fg(p.muted)),
                Rect {
                    y: inner.bottom().saturating_sub(1),
                    height: 1,
                    ..inner
                },
            );
        }
    }
}

fn project_item(
    row: &ProjectRow,
    current: bool,
    name_col: usize,
    width: usize,
    p: Palette,
) -> ListItem<'static> {
    let mut badges = Vec::new();
    if current {
        badges.push(Span::styled("  current", p.normal().fg(p.accent_light())));
    }
    match row.agents_running {
        Some(running) if running > 0 => {
            badges.push(Span::styled(
                format!("  {running} running"),
                p.normal().fg(p.good),
            ));
        }
        Some(_) => {}
        None => badges.push(Span::styled("  status unknown", p.normal().fg(p.faint()))),
    }
    if row.owner_unread.is_some_and(|unread| unread > 0) {
        badges.push(Span::styled("  unread", p.normal().fg(p.accent)));
    }
    let badge_width: usize = badges.iter().map(|span| cells::cells(&span.content)).sum();
    let name = cells::cut(&display(&row.name), name_col);
    let pad = name_col.saturating_sub(cells::cells(&name)) + 2;
    let root_room = width.saturating_sub(name_col + 2 + badge_width);
    let root = row
        .root
        .as_deref()
        .map_or_else(|| "location unknown".to_owned(), display);
    let mut spans = vec![
        Span::styled(name, p.normal().fg(p.text).add_modifier(Modifier::BOLD)),
        Span::raw(" ".repeat(pad)),
        Span::styled(cells::tail(&root, root_room), p.normal().fg(p.muted)),
    ];
    spans.extend(badges);
    ListItem::new(Line::from(spans))
}

#[cfg(test)]
mod tests;
