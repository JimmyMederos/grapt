//! Interactive permissions modal: switch permission presets and withdraw exact sandbox grants.
use crate::transcript::{markdown::literal, palette::Palette};
use crossterm::event::KeyCode;
use grapt_api::wire::{SandboxGrantDto, SandboxGrantScopeDto};
use grapt_client::{wire::SessionWireId, Client, Connection};
use ratatui::{
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

struct ModeRow {
    name: &'static str,
    arg: &'static str,
    description: &'static str,
    dangerous: bool,
}

const MODES: [ModeRow; 4] = [
    ModeRow {
        name: "inspect",
        arg: "inspect",
        description: "read and search only; deny mutations",
        dangerous: false,
    },
    ModeRow {
        name: "author",
        arg: "author",
        description: "file changes; no command execution",
        dangerous: false,
    },
    ModeRow {
        name: "maintainer",
        arg: "maintainer",
        description:
            "workspace files and ordinary commands (sandboxed when available); ask if destructive",
        dangerous: false,
    },
    ModeRow {
        name: "bypass",
        arg: "bypass confirm",
        description: "disable all permission checks (requires second Enter)",
        dangerous: true,
    },
];

#[derive(Debug)]
pub struct Snapshot {
    pub session: SessionWireId,
    pub rows: Result<Vec<SandboxGrantDto>, std::sync::Arc<grapt_client::client::GrantError>>,
    pub policy: String,
    pub notice: String,
}

impl Snapshot {
    /// The grants last read for the selected Session, without a request.
    pub fn of<C: Connection>(client: &Client<C>, notice: String) -> Option<Self> {
        let session = client.selected()?.clone();
        let rows = client
            .sandbox_grants()
            .map(|rows| rows.unwrap_or_default().to_vec());
        Some(Self {
            session,
            rows,
            policy: client
                .preset_line()
                .unwrap_or_else(|| "Preset unavailable".into()),
            notice,
        })
    }
}

#[derive(Debug)]
pub struct Request {
    pub session: SessionWireId,
    pub grant: SandboxGrantDto,
}

#[derive(Debug)]
pub enum Action {
    Revoke(Request),
    SelectMode(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Modes,
    Grants,
}

fn parse_effective(policy: &str) -> Option<&str> {
    policy
        .split(" | effective: ")
        .nth(1)?
        .split(" | ")
        .next()?
        .split_whitespace()
        .next()
        .filter(|s| !s.is_empty())
}

pub struct Pane {
    snapshot: Snapshot,
    focus: Focus,
    mode_selected: usize,
    confirm_bypass: bool,
    selected: usize,
    scroll: usize,
    page: usize,
    pending: bool,
}

impl Pane {
    pub fn new(snapshot: Snapshot) -> Self {
        let has_grants = snapshot.rows.as_ref().is_ok_and(|rows| !rows.is_empty());
        let effective = parse_effective(&snapshot.policy);
        let mode_selected = effective
            .and_then(|name| {
                MODES
                    .iter()
                    .position(|mode| mode.name.eq_ignore_ascii_case(name))
            })
            .unwrap_or(2);
        Self {
            snapshot,
            focus: if has_grants {
                Focus::Grants
            } else {
                Focus::Modes
            },
            mode_selected,
            confirm_bypass: false,
            selected: 0,
            scroll: 0,
            page: 1,
            pending: false,
        }
    }

    pub fn retry(&mut self) {
        self.pending = false;
    }

    pub fn key(&mut self, key: KeyCode) -> Option<Action> {
        let has_grants = self
            .snapshot
            .rows
            .as_ref()
            .is_ok_and(|rows| !rows.is_empty());
        if key == KeyCode::Tab && has_grants {
            self.focus = match self.focus {
                Focus::Modes => Focus::Grants,
                Focus::Grants => Focus::Modes,
            };
            self.confirm_bypass = false;
            return None;
        }
        match self.focus {
            Focus::Modes => match key {
                KeyCode::Up => {
                    self.mode_selected = self.mode_selected.saturating_sub(1);
                    self.confirm_bypass = false;
                }
                KeyCode::Down => {
                    self.mode_selected = (self.mode_selected + 1).min(MODES.len() - 1);
                    self.confirm_bypass = false;
                }
                KeyCode::Enter if !self.pending => {
                    let mode = &MODES[self.mode_selected];
                    if mode.dangerous && !self.confirm_bypass {
                        self.confirm_bypass = true;
                        return None;
                    }
                    self.confirm_bypass = false;
                    self.pending = true;
                    return Some(Action::SelectMode(mode.arg));
                }
                _ => {}
            },
            Focus::Grants => {
                let rows = self.snapshot.rows.as_ref().ok()?;
                match key {
                    KeyCode::Up => {
                        self.selected = self.selected.saturating_sub(1);
                        self.scroll = 0;
                    }
                    KeyCode::Down => {
                        self.selected = (self.selected + 1).min(rows.len().saturating_sub(1));
                        self.scroll = 0;
                    }
                    KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(self.page),
                    KeyCode::PageDown => self.scroll = self.scroll.saturating_add(self.page),
                    KeyCode::Home => self.scroll = 0,
                    KeyCode::End => self.scroll = usize::MAX,
                    KeyCode::Enter if !self.pending => {
                        let grant = rows.get(self.selected)?.clone();
                        self.pending = true;
                        return Some(Action::Revoke(Request {
                            session: self.snapshot.session.clone(),
                            grant,
                        }));
                    }
                    _ => {}
                }
            }
        }
        None
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>, mut area: Rect, p: Palette) {
        if area.width < 34 || area.height < 12 {
            area = frame.area();
        }
        frame.render_widget(Clear, area);
        let panel_bg = p.normal().bg(p.panel);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(panel_bg.fg(p.rule()))
            .title(Span::styled(
                " Permissions ",
                panel_bg.fg(p.text).add_modifier(Modifier::BOLD),
            ))
            .style(panel_bg);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.is_empty() {
            return;
        }
        let header_lines = self.mode_lines(usize::from(inner.width), p);
        let header_h = (header_lines.len() as u16).min(inner.height.saturating_sub(2));
        frame.render_widget(
            Paragraph::new(header_lines).style(panel_bg),
            Rect {
                height: header_h,
                ..inner
            },
        );
        let content = Rect {
            y: inner.y.saturating_add(header_h).saturating_add(1),
            height: inner.height.saturating_sub(header_h + 3),
            ..inner
        };
        self.draw_grants_body(frame, content, p);
        self.draw_footer_hint(frame, inner, p);
    }

    fn mode_lines(&self, width: usize, p: Palette) -> Vec<Line<'static>> {
        let panel_bg = p.normal().bg(p.panel);
        let effective = parse_effective(&self.snapshot.policy);
        let mut lines = vec![Line::styled(
            grapt_client::cells::cut(&literal(&self.snapshot.policy), width),
            panel_bg.fg(p.muted),
        )];
        if !self.snapshot.notice.trim().is_empty() {
            lines.push(Line::styled(
                grapt_client::cells::cut(&literal(&self.snapshot.notice), width),
                panel_bg.fg(p.muted),
            ));
        }
        lines.push(Line::default());
        let mode_title = if self.focus == Focus::Modes {
            "Mode"
        } else {
            "Mode (Tab to switch)"
        };
        lines.push(Line::styled(
            mode_title,
            panel_bg.fg(p.muted).add_modifier(Modifier::BOLD),
        ));
        for (idx, mode) in MODES.iter().enumerate() {
            lines.push(self.mode_row(idx, mode, effective, width, p));
        }
        if self.confirm_bypass {
            lines.push(Line::styled(
                grapt_client::cells::cut(
                    "Press Enter again to confirm bypass (disables all permission checks).",
                    width,
                ),
                panel_bg.fg(p.bad).add_modifier(Modifier::BOLD),
            ));
        }
        lines
    }

    fn mode_row(
        &self,
        idx: usize,
        mode: &ModeRow,
        effective: Option<&str>,
        width: usize,
        p: Palette,
    ) -> Line<'static> {
        let chosen = self.focus == Focus::Modes && idx == self.mode_selected;
        let current = effective.is_some_and(|e| e.eq_ignore_ascii_case(mode.name));
        let row_bg = if chosen { p.selection() } else { p.panel };
        let marker = if chosen { "› " } else { "  " };
        let name_color = if mode.dangerous {
            p.bad
        } else if chosen {
            p.text
        } else {
            p.muted
        };
        let mut spans = vec![
            Span::styled(marker, p.normal().fg(p.accent).bg(row_bg)),
            Span::styled(
                format!("{:<11}", mode.name),
                p.normal()
                    .fg(name_color)
                    .bg(row_bg)
                    .add_modifier(if chosen || current {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
        ];
        let desc = format!(" {}", mode.description);
        let badge = if current { " · current" } else { "" };
        let rem = width.saturating_sub(13 + badge.len());
        if rem > 2 {
            spans.push(Span::styled(
                grapt_client::cells::cut(&desc, rem),
                p.normal()
                    .fg(if chosen { p.text } else { p.muted })
                    .bg(row_bg),
            ));
        }
        if !badge.is_empty() {
            spans.push(Span::styled(
                badge,
                p.normal()
                    .fg(if mode.dangerous {
                        p.bad
                    } else {
                        p.accent_light()
                    })
                    .bg(row_bg),
            ));
        }
        let used: usize = spans
            .iter()
            .map(|s| grapt_client::cells::cells(s.content.as_ref()))
            .sum();
        let pad = width.saturating_sub(used);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), p.normal().bg(row_bg)));
        }
        Line::from(spans).style(p.normal().bg(row_bg))
    }

    fn draw_grants_body(&mut self, frame: &mut Frame<'_>, content: Rect, p: Palette) {
        if content.height == 0 {
            return;
        }
        let panel_bg = p.normal().bg(p.panel);
        let text = match &self.snapshot.rows {
            Err(error) => format!("Grant list unavailable: {error}"),
            Ok(rows) => match rows.get(self.selected) {
                None => "Sandbox grants: none in this session or project.".into(),
                Some(grant) => {
                    let scope = match grant.scope().get() {
                        SandboxGrantScopeDto::Run => "This run",
                        SandboxGrantScopeDto::Session => "This session",
                        SandboxGrantScopeDto::Project => "Always for this project",
                    };
                    let operation = grant
                        .operation()
                        .as_present()
                        .map(|operation| format!("\nOperation: {}", operation.as_inner()))
                        .unwrap_or_default();
                    format!(
                        "Sandbox grant {}/{} · {scope}{operation}\n{}",
                        self.selected + 1,
                        rows.len(),
                        grant.resource().get().as_str()
                    )
                }
            },
        };
        let rows = grapt_client::cells::wrap(&literal(&text), usize::from(content.width.max(1)));
        self.page = usize::from(content.height).max(1);
        self.scroll = self.scroll.min(rows.len().saturating_sub(self.page));
        let end = self.scroll.saturating_add(self.page).min(rows.len());
        frame.render_widget(
            Paragraph::new(rows[self.scroll..end].join("\n")).style(panel_bg.fg(
                if self.focus == Focus::Grants {
                    p.text
                } else {
                    p.muted
                },
            )),
            content,
        );
    }

    fn draw_footer_hint(&self, frame: &mut Frame<'_>, inner: Rect, p: Palette) {
        let panel_bg = p.normal().bg(p.panel);
        let has_grants = self
            .snapshot
            .rows
            .as_ref()
            .is_ok_and(|rows| !rows.is_empty());
        let hint = if self.pending {
            "Applying change… · Esc close"
        } else if self.focus == Focus::Modes {
            if has_grants {
                "↑↓ choose mode · Enter apply · Tab sandbox grants · Esc close"
            } else {
                "↑↓ choose mode · Enter apply · Esc close"
            }
        } else {
            "↑↓ select grant · PgUp/PgDn review · Enter revoke · Tab modes · Esc close"
        };
        frame.render_widget(
            Paragraph::new(grapt_client::cells::cut(hint, usize::from(inner.width)))
                .style(panel_bg.fg(p.muted)),
            Rect {
                x: inner.x,
                y: inner.bottom().saturating_sub(1),
                width: inner.width,
                height: 1,
            },
        );
    }
}

#[cfg(test)]
mod tests;
