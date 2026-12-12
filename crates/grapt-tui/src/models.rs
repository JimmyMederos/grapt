//! Catalog names and choices.
//! Copyright 2025 OpenAI (licenses/openai-codex/).
use crate::transcript::{markdown::literal, palette::Palette};
use crossterm::event::KeyCode;
use grapt_client::{
    cells,
    wire::{ModelRow, Spelled},
};
use ratatui::{
    layout::{Alignment, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::{
        Block, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar,
        ScrollbarOrientation, ScrollbarState,
    },
    Frame,
};

fn name(model: &ModelRow) -> String {
    literal(if model.name.is_empty() {
        model.id.spelled()
    } else {
        &model.name
    })
    .replace('\n', " ")
}

pub(crate) fn effort(model: &ModelRow) -> String {
    model
        .variant
        .as_ref()
        .map(|v| literal(v.spelled()).replace('\n', " "))
        .unwrap_or_else(|| {
            model
                .default_effort
                .as_ref()
                .map(|effort| format!("{} (default)", literal(effort.spelled()).replace('\n', " ")))
                .unwrap_or_else(|| "default effort".into())
        })
}

/// The reported tool surface. An unreported capability renders as unknown,
/// never as a denial the catalog did not make.
pub(crate) fn tools(model: &ModelRow) -> &'static str {
    match model.capabilities.tools {
        Some(true) => "tools",
        Some(false) => "no tools",
        None => "tools —",
    }
}

pub fn chip(model: Option<&ModelRow>, width: usize) -> String {
    let Some(model) = model else {
        return cells::cut("Model unavailable", width);
    };
    let suffix = model
        .variant
        .as_ref()
        .or(model.default_effort.as_ref())
        .map(|effort| format!(" · {}", literal(effort.spelled()).replace('\n', " ")))
        .unwrap_or_default();
    let prefix = literal(model.id.spelled()).replace('\n', " ");
    let available = width.saturating_sub(cells::cells(&suffix));
    format!(
        "{}{}",
        cells::cut(&prefix, available),
        cells::cut(&suffix, width)
    )
}

fn same(a: &ModelRow, b: &ModelRow) -> bool {
    a.id == b.id && a.provider_id == b.provider_id && a.variant == b.variant
}

#[derive(Default)]
pub struct Picker {
    rows: Option<Vec<ModelRow>>,
    selected: usize,
    query: String,
    offset: usize,
    page: usize,
    pub pending: bool,
}

impl Picker {
    pub fn loaded(&mut self, rows: Vec<ModelRow>, current: Option<&ModelRow>) {
        self.selected = current
            .and_then(|current| rows.iter().position(|row| same(row, current)))
            .unwrap_or(0);
        self.rows = Some(rows);
        self.filtered();
    }

    fn entries(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        self.rows
            .as_deref()
            .unwrap_or_default()
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                let label = format!(
                    "{} {} {} {}",
                    name(row),
                    row.provider_id.spelled(),
                    effort(row),
                    tools(row)
                );
                label.to_lowercase().contains(&query).then_some(index)
            })
            .collect()
    }

    pub fn selected(&self) -> Option<&ModelRow> {
        let rows = self.rows.as_ref()?;
        self.entries()
            .contains(&self.selected)
            .then(|| rows.get(self.selected))
            .flatten()
    }

    pub fn insert(&mut self, text: &str) -> bool {
        if self.query.len().saturating_add(text.len()) > 256 {
            return false;
        }
        self.query
            .extend(text.chars().filter(|ch| !ch.is_control()));
        self.filtered();
        true
    }

    pub fn clear_filter(&mut self) {
        self.query.clear();
        self.filtered();
    }

    fn filtered(&mut self) {
        let entries = self.entries();
        if !entries.contains(&self.selected) {
            self.selected = entries.first().copied().unwrap_or(0);
        }
        self.offset = 0;
    }

    pub fn key(&mut self, key: KeyCode) {
        match key {
            KeyCode::Char(ch) if !ch.is_control() => {
                self.insert(&ch.to_string());
                return;
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.filtered();
                return;
            }
            _ => {}
        }
        let entries = self.entries();
        let current = entries
            .iter()
            .position(|&index| index == self.selected)
            .unwrap_or(0);
        let last = entries.len().saturating_sub(1);
        let next = match key {
            KeyCode::Up => current.saturating_sub(1),
            KeyCode::Down => current.saturating_add(1).min(last),
            KeyCode::PageUp => current.saturating_sub(self.page.max(1)),
            KeyCode::PageDown => current.saturating_add(self.page.max(1)).min(last),
            KeyCode::Home => 0,
            KeyCode::End => last,
            _ => return,
        };
        self.selected = entries.get(next).copied().unwrap_or(0);
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        current: Option<&ModelRow>,
        p: Palette,
    ) {
        frame.render_widget(Clear, area);
        let block = models_block(self.pending, p);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let query_str = literal(&self.query);
        let search_line = Line::from(vec![
            Span::styled(
                " > ",
                p.normal()
                    .bg(p.panel)
                    .fg(p.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                cells::tail(&query_str, usize::from(inner.width.saturating_sub(3))),
                p.normal().bg(p.panel).fg(p.text),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(search_line).style(p.normal().bg(p.panel)),
            Rect {
                height: inner.height.min(1),
                ..inner
            },
        );
        let list_full = Rect {
            y: inner.y.saturating_add(u16::from(inner.height > 0)),
            height: inner.height.saturating_sub(2),
            ..inner
        };
        self.page = usize::from(list_full.height).max(1);
        let entries = self.entries();
        let show_scroll = entries.len() > usize::from(list_full.height) && list_full.width > 3;
        let list = Rect {
            width: list_full.width.saturating_sub(u16::from(show_scroll)),
            ..list_full
        };
        let Some(rows) = self.rows.as_ref() else {
            frame.render_widget(
                Paragraph::new("Loading offered models…").style(p.normal().bg(p.panel).fg(p.muted)),
                list,
            );
            return;
        };
        if entries.is_empty() {
            frame.render_widget(
                Paragraph::new(if rows.is_empty() {
                    "No models offered"
                } else {
                    "No matching models"
                })
                .style(p.normal().bg(p.panel).fg(p.muted)),
                list,
            );
        } else {
            let items: Vec<ListItem<'_>> = entries
                .iter()
                .map(|&index| model_list_item(&rows[index], current, p))
                .collect();
            let selected_pos = entries.iter().position(|&index| index == self.selected);
            let mut state = ListState::default()
                .with_offset(self.offset)
                .with_selected(selected_pos);
            frame.render_stateful_widget(
                List::new(items)
                    .style(p.normal().bg(p.panel).fg(p.muted))
                    .highlight_symbol("› ")
                    .highlight_style(p.normal().fg(p.text).bg(p.selection())),
                list,
                &mut state,
            );
            self.offset = state.offset();
            if show_scroll {
                draw_models_scrollbar(
                    frame,
                    Rect {
                        x: list_full.right().saturating_sub(1),
                        width: 1,
                        ..list_full
                    },
                    entries.len(),
                    usize::from(list.height),
                    selected_pos.unwrap_or(self.offset),
                    p,
                );
            }
        }
        if inner.height > 1 {
            frame.render_widget(
                Paragraph::new("↑↓ PgUp/PgDn · type to filter · Enter select · Esc close")
                    .style(p.normal().bg(p.panel).fg(p.muted)),
                Rect {
                    y: inner.bottom().saturating_sub(1),
                    height: 1,
                    ..inner
                },
            );
        }
    }
}

fn models_block(pending: bool, p: Palette) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_style(p.normal().bg(p.panel).fg(p.faint()))
        .title(Line::styled(
            if pending {
                " Selecting model… "
            } else {
                " Model "
            },
            p.normal()
                .bg(p.panel)
                .fg(p.text)
                .add_modifier(Modifier::BOLD),
        ))
        .title(
            Line::styled(" esc close ", p.normal().bg(p.panel).fg(p.muted))
                .alignment(Alignment::Right),
        )
        .title_bottom(Line::styled(
            " Ctrl+U clear filter ",
            p.normal().bg(p.panel).fg(p.muted),
        ))
        .style(p.normal().bg(p.panel))
}

fn model_list_item<'a>(row: &ModelRow, current: Option<&ModelRow>, p: Palette) -> ListItem<'a> {
    let is_current = current.is_some_and(|current| same(row, current));
    let mut spans = vec![Span::raw(format!(
        "{}  {} · {} · {}",
        name(row),
        literal(row.provider_id.spelled()),
        effort(row),
        tools(row),
    ))];
    if is_current {
        spans.push(Span::styled("  current", p.normal().fg(p.accent_light())));
    }
    if !row.enabled {
        spans.push(Span::styled(" · disabled", p.normal().fg(p.muted)));
    }
    ListItem::new(Line::from(spans))
}

fn draw_models_scrollbar(
    frame: &mut Frame<'_>,
    area: Rect,
    total: usize,
    viewport: usize,
    position: usize,
    p: Palette,
) {
    let mut sb = ScrollbarState::new(total)
        .viewport_content_length(viewport)
        .position(position);
    frame.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_style(p.normal().bg(p.panel).fg(p.rule()))
            .thumb_style(p.normal().bg(p.panel).fg(p.muted)),
        area,
        &mut sb,
    );
}

#[cfg(test)]
mod tests;
