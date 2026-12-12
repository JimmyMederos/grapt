//! Sheet 7 subagent views: single-row Agent Strip above the prompt box,
//! `Alt+↓` All Agents pop-up with dimmed backdrop, and pinned helper header.
use crate::backend::stateengine::Seat;
use crate::ids::Agent;
use crate::transcript::{markdown::literal, palette::Palette};
use grapt_client::{
    cells::{cells, cut},
    wire::SessionWireId,
};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Widget},
    Frame,
};
use std::{collections::HashMap, time::Duration};
use tokio::time::Instant;

pub mod seat_view;
pub mod seats;

/// Longer families scroll through this many rows in the `Alt+↓` pop-up.
const MAX_ROWS: usize = 8;

/// The lead first, then its helpers in reported spawn order.
pub fn family(agents: &[Agent]) -> Vec<Agent> {
    let Some(current) = agents.iter().find(|agent| agent.current) else {
        return Vec::new();
    };
    let root = current.row.parent.as_ref().unwrap_or(&current.row.id);
    let mut rows: Vec<_> = agents
        .iter()
        .filter(|agent| &agent.row.id == root || agent.row.parent.as_ref() == Some(root))
        .cloned()
        .collect();
    rows.sort_by_key(|agent| {
        (
            &agent.row.id != root,
            agent.row.detail.created_ms.unwrap_or(u64::MAX),
        )
    });
    rows
}

pub fn waiting(status: &str) -> bool {
    status == "waiting for provider slot"
        || status.starts_with("waiting for provider slot (position ")
}

pub fn running(status: &str) -> bool {
    matches!(
        status,
        "running" | "retrying" | "compacting" | "waiting for permission" | "waiting for question"
    ) || waiting(status)
}

pub fn done(status: &str) -> bool {
    matches!(status, "completed" | "succeeded")
}

pub fn failed(status: &str) -> bool {
    matches!(status, "failed" | "interrupted")
}

/// Real name of the lead agent (never a hardcoded "main" label).
pub fn lead_name(agents: &[Agent], fallback: Option<&str>) -> String {
    let lead = family(agents).into_iter().next();
    if let Some(lead) = lead {
        if let Some(name) = lead
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return literal(name).replace('\n', " ");
        }
        if let Some(name) = lead
            .row
            .detail
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
        {
            return literal(name).replace('\n', " ");
        }
    }
    fallback
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
        .map(|s| literal(s).replace('\n', " "))
        .unwrap_or_else(|| "grapt".to_owned())
}

/// Short name of a helper session (drop generic "subagent" labels).
pub fn helper_name(agent: &Agent) -> String {
    if let Some(name) = agent
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return literal(name).replace('\n', " ");
    }
    let clean = literal(&agent.row.title).replace(['\n', '\t'], " ");
    if let Some((first, _)) = clean.trim().split_once(' ') {
        if !first.is_empty() {
            return first.to_owned();
        }
    }
    if !clean.trim().is_empty() {
        return clean.trim().to_owned();
    }
    agent
        .row
        .detail
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| literal(s).replace('\n', " "))
        .unwrap_or_else(|| "helper".to_owned())
}

/// One-line task description for a helper row.
pub fn helper_task(agent: &Agent) -> String {
    let clean = literal(&agent.row.title).replace(['\n', '\t'], " ");
    let trimmed = clean.trim();
    if let Some((_, rest)) = trimmed.split_once(' ') {
        let rest = rest.trim();
        if !rest.is_empty() {
            return rest.to_owned();
        }
    }
    String::new()
}

/// Returns `(helper_name, lead_name)` when the currently viewed session is a child helper.
pub fn viewing_helper(agents: &[Agent], lead_fallback: Option<&str>) -> Option<(String, String)> {
    let current = agents
        .iter()
        .find(|agent| agent.current && agent.row.parent.is_some())?;
    Some((helper_name(current), lead_name(agents, lead_fallback)))
}

/// Number of actively running child helpers in the current family.
pub fn running_helpers(agents: &[Agent]) -> usize {
    let fam = family(agents);
    let root = fam.first().map(|a| &a.row.id);
    fam.iter()
        .filter(|a| Some(&a.row.id) != root && running(&a.status))
        .count()
}

pub enum Action {
    View(SessionWireId),
    Interrupt(SessionWireId),
}

/// Presentation state only: timers use `tokio::time::Instant` observations.
#[derive(Default)]
pub struct Switcher {
    started: HashMap<SessionWireId, Instant>,
    finished: HashMap<SessionWireId, Duration>,
    viewed_failures: HashMap<SessionWireId, Option<u64>>,
    now: Option<Instant>,
    pub focus: Option<usize>,
    hover: Option<usize>,
    top: usize,
    /// Bounding rect of the active `Alt+↓` pop-up list rows (empty when closed).
    pub area: Rect,
    /// Bounding rect of the pinned `Viewing <helper>` back bar (empty on lead).
    back: Rect,
    /// Clickable member spans on the single-row Agent Strip.
    strip_hits: Vec<(u16, u16, u16, SessionWireId)>,
    /// Clickable `alt+↓ all agents` region on the right of the Agent Strip.
    all_agents_hit: Rect,
    visible: Vec<SessionWireId>,
    stamp: u64,
    /// The focus and viewed session last used to place the pop-up scroll window.
    placed: Option<(Option<usize>, Option<SessionWireId>)>,
    pub action: Option<Action>,
    /// StateEngine seat ids the open pop-up lists after the local family.
    seat_ids: Vec<String>,
    /// The seat the pop-up focus is pinned to, so a refresh never moves it.
    seat_focus: Option<String>,
    /// A seat stop pressed once, waiting for its confirming press.
    armed: Option<seats::ArmedStop>,
    /// The StateEngine seat shown in place of the local conversation.
    viewing_seat: Option<String>,
}

impl Switcher {
    /// Active family members (running/waiting/idle or unacknowledged failure),
    /// matching lifecycle visibility rules so finished families auto-collapse.
    pub(crate) fn members(&self, agents: &[Agent]) -> Vec<Agent> {
        let members = family(agents);
        let root = members.first().map(|agent| agent.row.id.clone());
        members
            .into_iter()
            .filter(|agent| {
                root.as_ref() == Some(&agent.row.id)
                    || match agent.status.as_str() {
                        "completed" | "succeeded" | "interrupted" => false,
                        "failed" => {
                            self.viewed_failures.get(&agent.row.id)
                                != Some(&agent.row.detail.updated_ms)
                        }
                        _ => true,
                    }
            })
            .collect()
    }

    /// Single-row Agent Strip + top faint rule (2 rows) above the prompt box,
    /// shown only while helpers are active, an unseen failure exists, or viewing a helper.
    pub fn height(&self, agents: &[Agent], seats: &[Seat], viewport: u16) -> u16 {
        if viewport < 10 {
            return 0;
        }
        if seats::live(seats).next().is_some() {
            return 2;
        }
        let all = family(agents);
        if all.len() < 2 {
            return 0;
        }
        let active = self.members(agents).len() >= 2;
        let in_child = all.iter().any(|a| a.current && a.row.parent.is_some());
        if active || in_child {
            2
        } else {
            0
        }
    }

    /// Record when members were first seen running; returns whether paint state changed.
    pub fn observe(&mut self, agents: &[Agent], now: Instant) -> bool {
        let members = family(agents);
        let before = self.started.len();
        self.started
            .retain(|id, _| members.iter().any(|a| &a.row.id == id));
        self.finished
            .retain(|id, _| members.iter().any(|a| &a.row.id == id));
        self.viewed_failures
            .retain(|id, _| agents.iter().any(|a| &a.row.id == id));
        let mut changed = self.started.len() != before;
        for agent in &members {
            if agent.current && agent.row.parent.is_some() && agent.status == "failed" {
                let mark = agent.row.detail.updated_ms;
                if self.viewed_failures.insert(agent.row.id.clone(), mark) != Some(mark) {
                    changed = true;
                }
            }
            if running(&agent.status) {
                self.finished.remove(&agent.row.id);
                self.started.entry(agent.row.id.clone()).or_insert_with(|| {
                    changed = true;
                    now
                });
            } else if let Some(started) = self.started.remove(&agent.row.id) {
                self.finished
                    .insert(agent.row.id.clone(), now.saturating_duration_since(started));
                changed = true;
            }
        }
        self.now = (!self.started.is_empty()).then_some(now);
        if changed {
            self.stamp = self.stamp.wrapping_add(1);
        }
        changed
    }

    pub fn ticking(&self) -> bool {
        !self.started.is_empty()
    }

    pub fn tick(&mut self, now: Instant) -> bool {
        if self.started.is_empty() {
            return false;
        }
        let previous = self.now.replace(now);
        let changed = previous.is_none_or(|was| {
            self.started.values().any(|start| {
                now.saturating_duration_since(*start).as_secs()
                    != was.saturating_duration_since(*start).as_secs()
            })
        });
        if changed {
            self.stamp = self.stamp.wrapping_add(1);
        }
        changed
    }

    pub fn view(&self) -> (Option<usize>, Option<usize>, usize, u64) {
        (self.focus, self.hover, self.top, self.stamp)
    }

    fn elapsed(&self, id: &SessionWireId) -> Option<Duration> {
        if let Some(started) = self.started.get(id) {
            return Some(self.now.map_or(Duration::ZERO, |now| {
                now.saturating_duration_since(*started)
            }));
        }
        self.finished.get(id).copied()
    }

    fn hit_popup(&self, column: u16, row: u16) -> Option<usize> {
        if self.focus.is_none() || !self.area.contains(Position::new(column, row)) {
            return None;
        }
        let index = self.top + usize::from(row - self.area.y);
        (index < self.visible.len() + self.seat_ids.len()).then_some(index)
    }

    /// Hover follows the pointer over the `Alt+↓` pop-up; returns whether highlight changed.
    pub fn hover(&mut self, column: u16, row: u16) -> bool {
        let hover = self.hit_popup(column, row);
        std::mem::replace(&mut self.hover, hover) != hover
    }

    pub fn scroll(&mut self, column: u16, row: u16, rows: i64) -> bool {
        if self.hit_popup(column, row).is_none() {
            return false;
        }
        self.top = self.top.saturating_add_signed(-rows.signum() as isize);
        true
    }

    /// Clicks handle the helper header (`esc back`), the `Alt+↓` pop-up rows,
    /// and the single-row Agent Strip items / `alt+↓ all agents` trigger.
    pub fn click(&mut self, agents: &[Agent], column: u16, row: u16) -> bool {
        let pos = Position::new(column, row);
        if self.back.contains(pos) {
            if let Some(main) = family(agents).first() {
                self.action = Some(Action::View(main.row.id.clone()));
                self.focus = None;
            }
            return true;
        }
        if let Some(index) = self.hit_popup(column, row) {
            if let Some(agent) = family(agents).get(index) {
                self.focus = None;
                self.action = Some(Action::View(agent.row.id.clone()));
            } else {
                // A StateEngine seat: select it for its keys.
                self.focus_row(self.visible.len(), index);
            }
            return true;
        }
        if self.all_agents_hit.contains(pos) {
            let all = family(agents);
            if all.len() >= 2 {
                self.focus = all.iter().position(|a| a.current).or(Some(0));
                self.stamp = self.stamp.wrapping_add(1);
            }
            return true;
        }
        for (y, x0, x1, id) in &self.strip_hits {
            if row == *y && column >= *x0 && column < *x1 {
                self.focus = None;
                self.action = Some(Action::View(id.clone()));
                return true;
            }
        }
        false
    }

    /// Pinned 1-row panel-bg bar at the top of the transcript when inside a helper.
    pub fn draw_helper_header(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        agents: &[Agent],
        lead_fallback: Option<&str>,
        p: Palette,
    ) {
        self.back = Rect::default();
        if area.is_empty() {
            return;
        }
        let Some((helper, lead)) = viewing_helper(agents, lead_fallback) else {
            return;
        };
        self.back = area;
        Clear.render(area, buf);
        let bg = p.normal().bg(p.panel);
        let right = format!("esc back to {lead} ");
        let width = usize::from(area.width);
        let right_w = cells(&right);
        let left_budget = width.saturating_sub(right_w + 1);

        let prefix = " Viewing ";
        let suffix = format!(", a helper of {lead}");
        let mut spans = Vec::new();
        let mut used = 0usize;
        if left_budget > cells(prefix) {
            spans.push(Span::styled(prefix, bg.fg(p.muted)));
            used += cells(prefix);
            let name_fit = cut(&helper, left_budget.saturating_sub(used));
            used += cells(&name_fit);
            spans.push(Span::styled(
                name_fit,
                bg.fg(p.text).add_modifier(Modifier::BOLD),
            ));
            let rem = left_budget.saturating_sub(used);
            if rem > 0 {
                let suf_fit = cut(&suffix, rem);
                used += cells(&suf_fit);
                spans.push(Span::styled(suf_fit, bg.fg(p.muted)));
            }
        }
        let pad = width.saturating_sub(used + right_w);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), bg));
        }
        if width >= right_w {
            spans.push(Span::styled(right, bg.fg(p.faint())));
        }
        Paragraph::new(Line::from(spans))
            .style(bg)
            .render(area, buf);
    }

    /// Single-row Agent Strip above the prompt box (row 0 = faint rule, row 1 = strip).
    pub fn draw_strip(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        agents: &[Agent],
        seats: &[Seat],
        lead_fallback: Option<&str>,
        p: Palette,
    ) {
        self.strip_hits.clear();
        self.all_agents_hit = Rect::default();
        if area.is_empty() {
            return;
        }
        Clear.render(area, buf);
        let all = family(agents);
        if all.len() < 2 && seats::live(seats).next().is_none() {
            return;
        }
        let width = usize::from(area.width);
        // Row 0: faint horizontal rule.
        if area.height >= 2 {
            let rule = "─".repeat(width);
            Paragraph::new(rule)
                .style(p.normal().fg(p.rule()))
                .render(Rect { height: 1, ..area }, buf);
        }
        let row_area = if area.height >= 2 {
            Rect {
                y: area.y.saturating_add(1),
                height: 1,
                ..area
            }
        } else {
            area
        };
        let lead = lead_name(agents, lead_fallback);
        let hint = "alt+↓ all agents";
        let hint_w = cells(hint);
        let show_hint = width >= hint_w + 16;
        let left_budget = if show_hint {
            width.saturating_sub(hint_w + 3)
        } else {
            width.saturating_sub(1)
        };

        // Put currently viewed member first with pink `›`, then all other members in order.
        let current_idx = all.iter().position(|a| a.current).unwrap_or(0);
        let mut ordered = Vec::with_capacity(all.len());
        if let Some(current) = all.get(current_idx) {
            ordered.push((current_idx, current));
        }
        for (i, a) in all.iter().enumerate() {
            if i != current_idx {
                ordered.push((i, a));
            }
        }

        let mut spans: Vec<Span<'static>> = vec![Span::styled(" ", p.normal())];
        let mut col = 1usize;
        for (pos, (orig_idx, agent)) in ordered.into_iter().enumerate() {
            let name = if orig_idx == 0 {
                lead.clone()
            } else {
                helper_name(agent)
            };
            let is_current = pos == 0 && self.viewing_seat.is_none(); // else a seat is
            let (glyph, glyph_color) = status_glyph(agent, p);
            let item_w = cells(&name) + 2;
            let sep_w = if pos == 0 { 0 } else { 3 };
            if col + sep_w + item_w > left_budget {
                break;
            }
            if sep_w > 0 {
                spans.push(Span::styled("   ", p.normal()));
                col += sep_w;
            }
            let x0 = row_area.x.saturating_add(col as u16);
            if is_current {
                spans.push(Span::styled("› ", p.normal().fg(p.accent)));
                spans.push(Span::styled(
                    name,
                    p.normal().fg(p.text).add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::styled(name, p.normal().fg(p.slate())));
                spans.push(Span::styled(
                    format!(" {glyph}"),
                    p.normal().fg(glyph_color),
                ));
            }
            col += item_w;
            let x1 = row_area.x.saturating_add(col as u16);
            self.strip_hits
                .push((row_area.y, x0, x1, agent.row.id.clone()));
        }
        col = self.strip_seats(&mut spans, col, left_budget, seats, p);

        if show_hint {
            let pad = width.saturating_sub(col + hint_w + 1);
            if pad > 0 {
                spans.push(Span::styled(" ".repeat(pad), p.normal()));
            }
            let hx = row_area.x.saturating_add((col + pad) as u16);
            self.all_agents_hit = Rect::new(hx, row_area.y, hint_w as u16, 1);
            spans.push(Span::styled(hint, p.normal().fg(p.faint())));
        }
        Paragraph::new(Line::from(spans))
            .style(p.normal())
            .render(row_area, buf);
    }

    /// `Alt+↓` All Agents pop-up anchored directly above the prompt box, dimming the conversation.
    pub fn draw_popup(
        &mut self,
        frame: &mut Frame<'_>,
        conversation: Rect,
        composer_area: Rect,
        roster: Roster<'_>,
        lead_fallback: Option<&str>,
        p: Palette,
    ) {
        let Roster { agents, seats } = roster;
        self.area = Rect::default();
        if self.focus.is_none() {
            return;
        }
        let members = family(agents);
        let visible: Vec<_> = members.iter().map(|agent| agent.row.id.clone()).collect();
        if self.visible != visible {
            let focused = self.focus.and_then(|index| self.visible.get(index));
            if self.seat_focus.is_none() {
                self.focus = focused
                    .and_then(|id| visible.iter().position(|next| next == id))
                    .or_else(|| (!visible.is_empty()).then_some(0));
            }
            self.hover = None;
            self.placed = None;
            self.visible = visible;
        }
        self.sync_seats(members.len(), seats);
        let rows = members.len() + seats.len();
        if (members.len() < 2 && seats.is_empty()) || composer_area.width < 20 {
            self.focus = None;
            return;
        }
        self.focus = self.focus.map(|focus| focus.min(rows.saturating_sub(1)));

        // Dim the conversation behind the pop-up (Sheet 7 Panel 2).
        dim_area(frame.buffer_mut(), conversation);

        let list_rows = rows.min(MAX_ROWS) as u16;
        // Top border (1) + title (1) + list_rows + separator (1) + hint (1) + bottom border (1)
        let popup_h = (list_rows + 5).min(composer_area.y);
        if popup_h < 6 {
            return;
        }
        let popup = Rect::new(
            composer_area.x.saturating_add(1),
            composer_area.y.saturating_sub(popup_h),
            composer_area.width.saturating_sub(2),
            popup_h,
        );
        let panel_style = p.normal().bg(p.panel);
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(p.rule()).bg(p.panel))
            .style(panel_style);
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.width < 8 || inner.height < 4 {
            return;
        }

        let confirm = seats::confirm_hint(self.armed.as_ref(), seats);
        let list_area = draw_popup_chrome(frame, inner, running_helpers(agents), confirm, p);
        let rows_cap = usize::from(list_area.height);
        let current = members.iter().position(|a| a.current);
        let anchor = self.focus.or(current).unwrap_or(0);
        let key = (
            self.focus,
            current.map(|index| members[index].row.id.clone()),
        );
        if self.placed.as_ref() != Some(&key) {
            self.top = self
                .top
                .min(anchor)
                .max((anchor + 1).saturating_sub(rows_cap));
            self.placed = Some(key);
        }
        self.top = self.top.min(rows.saturating_sub(rows_cap));
        self.area = list_area;

        let lead = lead_name(agents, lead_fallback);
        let name_col = name_column(&members, seats, &lead);

        for offset in 0..rows_cap.min(rows.saturating_sub(self.top)) {
            let index = self.top + offset;
            let line_area = Rect::new(list_area.x, list_area.y + offset as u16, list_area.width, 1);
            let selected = self.focus == Some(index) || self.hover == Some(index);
            let Some(agent) = members.get(index) else {
                if let Some(seat) = seats.get(index - members.len()) {
                    seats::popup_row(frame.buffer_mut(), line_area, seat, name_col, selected, p);
                }
                continue;
            };
            let name = if index == 0 {
                lead.clone()
            } else {
                helper_name(agent)
            };
            self.popup_row(
                frame.buffer_mut(),
                line_area,
                PopupRow {
                    agent,
                    is_lead: index == 0,
                    name: &name,
                    name_col,
                    selected,
                },
                p,
            );
        }
    }

    fn popup_row(&self, buf: &mut Buffer, area: Rect, row: PopupRow<'_>, p: Palette) {
        let PopupRow {
            agent,
            is_lead,
            name,
            name_col,
            selected,
        } = row;
        let bg = if selected {
            p.normal().bg(p.selection())
        } else {
            p.normal().bg(p.panel)
        };
        let (glyph, glyph_color) = status_glyph(agent, p);
        let elapsed = self.elapsed(&agent.row.id).map(clock);
        let tokens = agent
            .context
            .used
            .or(agent.row.detail.context_tokens)
            .filter(|&n| n > 0)
            .map(|n| format!("{} tokens", grapt_client::format::count(n)));
        let right = match (elapsed, tokens) {
            (Some(t), Some(tok)) => format!("{t} · {tok} "),
            (Some(t), None) => format!("{t} "),
            (None, Some(tok)) => format!("{tok} "),
            (None, None) => String::new(),
        };
        let width = usize::from(area.width);
        let right_fit = cut(&right, width / 3);
        let right_w = cells(&right_fit);

        let desc = if is_lead && agent.current {
            "you are here".to_owned()
        } else if is_lead {
            String::new()
        } else {
            helper_task(agent)
        };

        let mut spans = Vec::new();
        let mut used = 0usize;
        if selected {
            spans.push(Span::styled("› ", bg.fg(p.accent)));
        } else {
            spans.push(Span::styled("  ", bg));
        }
        used += 2;

        spans.push(Span::styled(format!("{glyph} "), bg.fg(glyph_color)));
        used += 2;

        let name_fit = cut(name, name_col);
        let name_pad = name_col.saturating_sub(cells(&name_fit)) + 2;
        // The viewed agent is bold text; every other name is slate, bold
        // while its row is selected.
        let name_style = if agent.current {
            bg.fg(p.text).add_modifier(Modifier::BOLD)
        } else if selected {
            bg.fg(p.slate()).add_modifier(Modifier::BOLD)
        } else {
            bg.fg(p.slate())
        };
        spans.push(Span::styled(name_fit, name_style));
        spans.push(Span::styled(" ".repeat(name_pad), bg));
        used += name_col + 2;

        let desc_budget = width.saturating_sub(used + right_w + 1);
        if !desc.is_empty() && desc_budget > 0 {
            let desc_fit = cut(&desc, desc_budget);
            used += cells(&desc_fit);
            let desc_style = if is_lead && agent.current {
                bg.fg(p.muted)
            } else {
                bg.fg(p.faint())
            };
            spans.push(Span::styled(desc_fit, desc_style));
        }
        let pad = width.saturating_sub(used + right_w);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), bg));
        }
        if !right_fit.is_empty() {
            spans.push(Span::styled(right_fit, bg.fg(p.faint())));
        }
        Paragraph::new(Line::from(spans))
            .style(bg)
            .render(area, buf);
    }
}

/// Everyone the `Alt+↓` pop-up lists: the local family, then StateEngine seats.
pub struct Roster<'a> {
    pub agents: &'a [Agent],
    pub seats: &'a [Seat],
}

/// The name column's width: the longest shown name, within 6..=18 cells.
fn name_column(members: &[Agent], seats: &[Seat], lead: &str) -> usize {
    members
        .iter()
        .enumerate()
        .map(|(i, a)| {
            if i == 0 {
                cells(lead)
            } else {
                cells(&helper_name(a))
            }
        })
        .chain(seats.iter().map(|seat| cells(&seats::name(seat))))
        .max()
        .unwrap_or(6)
        .clamp(6, 18)
}

struct PopupRow<'a> {
    agent: &'a Agent,
    is_lead: bool,
    name: &'a str,
    name_col: usize,
    selected: bool,
}

fn draw_popup_chrome(
    frame: &mut Frame<'_>,
    inner: Rect,
    working_count: usize,
    confirm: Option<String>,
    p: Palette,
) -> Rect {
    let panel_style = p.normal().bg(p.panel);
    let title_area = Rect { height: 1, ..inner };
    let title_right = "esc close";
    let tw = usize::from(title_area.width);
    let tpad = tw.saturating_sub(1 + cells("Agents") + cells(title_right) + 1);
    let title_line = Line::from(vec![
        Span::styled(" ", panel_style),
        Span::styled(
            "Agents",
            panel_style.fg(p.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ".repeat(tpad), panel_style),
        Span::styled(title_right, panel_style.fg(p.faint())),
    ]);
    frame.render_widget(Paragraph::new(title_line).style(panel_style), title_area);

    let rows_h = inner.height.saturating_sub(3);
    let list_area = Rect::new(inner.x, inner.y.saturating_add(1), inner.width, rows_h);
    let sep_y = list_area.bottom();
    frame.render_widget(
        Paragraph::new("─".repeat(usize::from(inner.width))).style(panel_style.fg(p.rule())),
        Rect::new(inner.x, sep_y, inner.width, 1),
    );

    let hint_y = sep_y.saturating_add(1);
    let right_hint = if working_count > 0 {
        format!("{working_count} working ")
    } else {
        String::new()
    };
    let left_hint = confirm.unwrap_or_else(|| " ↑↓ choose · enter open · x stop helper".to_owned());
    let hw = usize::from(inner.width);
    let left_fit = cut(&left_hint, hw.saturating_sub(cells(&right_hint) + 1));
    let hpad = hw.saturating_sub(cells(&left_fit) + cells(&right_hint));
    let hint_line = Line::from(vec![
        Span::styled(left_fit, panel_style.fg(p.faint())),
        Span::styled(" ".repeat(hpad), panel_style),
        Span::styled(right_hint, panel_style.fg(p.muted)),
    ]);
    frame.render_widget(
        Paragraph::new(hint_line).style(panel_style),
        Rect::new(inner.x, hint_y, inner.width, 1),
    );
    list_area
}

fn status_glyph(agent: &Agent, p: Palette) -> (&'static str, Color) {
    if running(&agent.status) {
        ("●", p.accent)
    } else if done(&agent.status) {
        ("✓", p.good)
    } else if failed(&agent.status) {
        ("✗", p.bad)
    } else {
        ("●", p.faint())
    }
}

fn dim_area(buf: &mut Buffer, area: Rect) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_style(cell.style().add_modifier(Modifier::DIM));
            }
        }
    }
}

fn clock(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        n if n >= 3600 => format!("{}h {}m", n / 3600, n / 60 % 60),
        n if n >= 60 => format!("{}m {}s", n / 60, n % 60),
        n => format!("{n}s"),
    }
}

#[cfg(test)]
mod tests;
