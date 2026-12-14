//! Sheet 7 subagent views: single-row Agent Strip above the prompt box and
//! pinned helper header; `Alt+↓` opens the Agents hub.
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
    style::{Color, Modifier},
    text::{Line, Span},
    widgets::{Clear, Paragraph, Widget},
};
use std::{collections::HashMap, time::Duration};
use tokio::time::Instant;

pub mod seat_view;
pub mod seats;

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
    /// Open the Agents hub on All.
    Hub,
}

/// Presentation state only: timers use `tokio::time::Instant` observations.
#[derive(Default)]
pub struct Switcher {
    started: HashMap<SessionWireId, Instant>,
    finished: HashMap<SessionWireId, Duration>,
    viewed_failures: HashMap<SessionWireId, Option<u64>>,
    now: Option<Instant>,
    /// Bounding rect of the pinned `Viewing <helper>` back bar (empty on lead).
    back: Rect,
    /// Clickable member spans on the single-row Agent Strip.
    strip_hits: Vec<(u16, u16, u16, SessionWireId)>,
    /// Clickable `alt+↓ all agents` region on the right of the Agent Strip.
    all_agents_hit: Rect,
    stamp: u64,
    pub action: Option<Action>,
    /// The StateEngine seat shown in place of the local conversation.
    pub(crate) viewing_seat: Option<String>,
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
    /// The strip's rows; it is secondary, so a short window collapses it
    /// (`Alt+↓` and the status line still reach every agent).
    pub fn height(&self, agents: &[Agent], seats: &[Seat], viewport: u16) -> u16 {
        if viewport < crate::composer::SHORT_HEIGHT {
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

    /// Changes whenever what the strip shows does.
    pub fn view(&self) -> u64 {
        self.stamp
    }

    pub(crate) fn elapsed(&self, id: &SessionWireId) -> Option<Duration> {
        if let Some(started) = self.started.get(id) {
            return Some(self.now.map_or(Duration::ZERO, |now| {
                now.saturating_duration_since(*started)
            }));
        }
        self.finished.get(id).copied()
    }

    /// Clicks handle the helper header (`esc back`), the strip's agents and
    /// its `alt+↓ all agents` trigger, which opens the Agents hub.
    pub fn click(&mut self, agents: &[Agent], column: u16, row: u16) -> bool {
        let pos = Position::new(column, row);
        if self.back.contains(pos) {
            if let Some(main) = family(agents).first() {
                self.action = Some(Action::View(main.row.id.clone()));
            }
            return true;
        }
        if self.all_agents_hit.contains(pos) {
            self.action = Some(Action::Hub);
            return true;
        }
        for (y, x0, x1, id) in &self.strip_hits {
            if row == *y && column >= *x0 && column < *x1 {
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
            spans.push(Span::styled(right, bg.fg(p.muted)));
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
            spans.push(Span::styled(hint, p.normal().fg(p.muted)));
        }
        Paragraph::new(Line::from(spans))
            .style(p.normal())
            .render(row_area, buf);
    }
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

#[cfg(test)]
mod tests;
