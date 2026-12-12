// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// . Modified by Grapt: reserve
// the right edge for the effective bypass warning, wrapping before clipping.
use super::{cells, fit, inner, Frame, Rect, Ui};
use crate::transcript::markdown::literal;
use grapt_client::{preset::BYPASS_INDICATOR, wire::Spelled};
use ratatui::{
    layout::Alignment,
    style::Modifier,
    text::{Line, Span},
    widgets::{Clear, Paragraph},
};

fn warning_area(area: Rect) -> Rect {
    if area.width > 2 {
        inner(area)
    } else {
        area
    }
}

pub fn footer_height(ui: &Ui, width: u16) -> u16 {
    let area = Rect::new(0, 0, width, 0);
    let warning_rows = if ui.bypass_permissions {
        cells::wrap(BYPASS_INDICATOR, usize::from(warning_area(area).width)).len()
    } else {
        0
    };
    let state = &super::footer(ui, usize::from(inner(area).width))[0];
    warning_rows.max(1) as u16 + u16::from(!state.is_empty())
}

pub(crate) fn active_agent_name(ui: &Ui) -> Option<String> {
    let current = ui.agents.iter().find(|agent| agent.current);
    let seat = super::title(&ui.title);
    seat.strip_suffix(" · seat")
        .or_else(|| current.and_then(|agent| agent.display_name.as_deref()))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| literal(name).replace('\n', " "))
}

pub(crate) fn permission_mode_label(ui: &Ui) -> Option<String> {
    if ui.bypass_permissions {
        return Some("bypass".to_owned());
    }
    let policy = ui.policy.as_deref()?;
    let effective = policy
        .split(" | effective: ")
        .nth(1)?
        .split(" | ")
        .next()?
        .split_whitespace()
        .next()?;
    (!effective.is_empty()).then(|| literal(effective).replace('\n', " ").to_lowercase())
}

fn is_home_directory(dir: &str, home_dir: Option<&str>) -> bool {
    let Some(home_str) = home_dir.filter(|value| !value.is_empty()) else {
        return false;
    };
    let normalize = |raw: &str| {
        let stripped = raw
            .strip_prefix("//?/")
            .or_else(|| raw.strip_prefix(r"\\?\"))
            .unwrap_or(raw)
            .replace('\\', "/");
        let trimmed = stripped.trim_end_matches('/');
        #[cfg(windows)]
        {
            trimmed.to_lowercase()
        }
        #[cfg(not(windows))]
        {
            trimmed.to_owned()
        }
    };
    normalize(dir) == normalize(home_str)
}

fn left_identity(ui: &Ui, max_width: usize, total_width: usize) -> Vec<Span<'static>> {
    let p = ui.palette;
    if max_width == 0 {
        return Vec::new();
    }
    let directory = ui.directory.as_deref().unwrap_or_default();
    // Below 48 cols, drop the project name and keep the agent name.
    let project = (total_width >= 48
        && !directory.is_empty()
        && !is_home_directory(directory, ui.home_dir.as_deref()))
    .then(|| {
        directory
            .rsplit(['/', '\\'])
            .find(|part| !part.is_empty())
            .map(|part| literal(part).replace('\n', " "))
            .filter(|part| !part.trim().is_empty())
    })
    .flatten();
    let agent = active_agent_name(ui);
    // A viewed StateEngine seat sits where a viewed helper would.
    let viewed = ui
        .seat_view
        .as_ref()
        .map(|view| {
            (
                view.name.clone(),
                crate::subagents::lead_name(&ui.agents, agent.as_deref()),
            )
        })
        .or_else(|| crate::subagents::viewing_helper(&ui.agents, agent.as_deref()));
    if let Some((helper, lead)) = viewed {
        let mut spans = Vec::new();
        let mut used = 0usize;
        if let Some(proj) = project {
            let proj_fit = fit(&proj, max_width.min(24));
            used += cells::cells(&proj_fit);
            spans.push(Span::styled(proj_fit, p.normal().fg(p.slate())));
            if max_width.saturating_sub(used) > 5 {
                spans.push(Span::styled(" · ", p.normal().fg(p.faint())));
                used += 3;
            }
        }
        let rem = max_width.saturating_sub(used);
        if rem > cells::cells(&helper) + 4 {
            let lead_fit = fit(&lead, rem.saturating_sub(cells::cells(&helper) + 3));
            used += cells::cells(&lead_fit) + 3;
            spans.push(Span::styled(lead_fit, p.normal().fg(p.slate())));
            spans.push(Span::styled(" › ", p.normal().fg(p.faint())));
        }
        let helper_rem = max_width.saturating_sub(used);
        if helper_rem > 0 {
            spans.push(Span::styled(
                fit(&helper, helper_rem),
                p.normal().fg(p.text).add_modifier(Modifier::BOLD),
            ));
        }
        return spans;
    }
    match (project, agent) {
        (Some(proj), Some(agent)) => {
            let proj_fit = fit(&proj, max_width);
            let proj_w = cells::cells(&proj_fit);
            let mut spans = vec![Span::styled(proj_fit, p.normal().fg(p.slate()))];
            let rem = max_width.saturating_sub(proj_w + 3);
            if rem >= 2 {
                spans.push(Span::styled(" · ", p.normal().fg(p.faint())));
                spans.push(Span::styled(
                    fit(&agent, rem),
                    p.normal().fg(p.text).add_modifier(Modifier::BOLD),
                ));
            }
            spans
        }
        (Some(proj), None) => vec![Span::styled(
            fit(&proj, max_width),
            p.normal().fg(p.slate()),
        )],
        (None, Some(agent)) => vec![Span::styled(
            fit(&agent, max_width),
            p.normal().fg(p.text).add_modifier(Modifier::BOLD),
        )],
        (None, None) => Vec::new(),
    }
}

fn right_status(ui: &Ui, max_width: usize, total_width: usize) -> Vec<Span<'static>> {
    let p = ui.palette;
    if max_width == 0 {
        return Vec::new();
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used_w = 0usize;
    if let Some(mode) = permission_mode_label(ui) {
        let mode_style = if ui.bypass_permissions {
            p.normal().fg(p.bad).add_modifier(Modifier::BOLD)
        } else {
            p.normal().fg(p.accent_light())
        };
        let mode_fit = fit(&mode, max_width);
        used_w = cells::cells(&mode_fit);
        spans.push(Span::styled(mode_fit, mode_style));
    }
    let ctx_pct = ui
        .agents
        .iter()
        .find(|agent| agent.current)
        .and_then(|agent| {
            if agent.context.error.is_some() {
                return None;
            }
            let (used, capacity) = agent.context.used.zip(agent.context.capacity)?;
            (capacity > 0 && used > 0)
                .then(|| (u128::from(used) * 100 / u128::from(capacity)).min(100))
        });
    let ctx_suffix = if total_width < 64 { "%" } else { "% context" };
    let ctx_text = ctx_pct.map(|pct| {
        if used_w > 0 {
            format!(" · {pct}{ctx_suffix}")
        } else {
            format!("{pct}{ctx_suffix}")
        }
    });
    let ctx_reserve = ctx_text.as_deref().map_or(0, cells::cells);

    // Sheet 9 breakpoints: at 80+ show model + effort; below 80 drop effort, then drop model if tight.
    if total_width >= 64 {
        let mut model_part = String::new();
        if let Some(model) = &ui.model {
            let id = literal(model.id.spelled()).replace('\n', " ");
            if used_w > 0 {
                model_part.push_str(" · ");
            }
            model_part.push_str(&id);
            if total_width >= 80 {
                let effort = model
                    .variant
                    .as_ref()
                    .or(model.default_effort.as_ref())
                    .map(|e| literal(e.spelled()).replace('\n', " "));
                if let Some(effort) = effort {
                    model_part.push_str(" · ");
                    model_part.push_str(&effort);
                }
            }
        }
        let avail = max_width.saturating_sub(used_w + ctx_reserve);
        if !model_part.is_empty() && avail >= 6 {
            let cut = fit(&model_part, avail);
            used_w += cells::cells(&cut);
            spans.push(Span::styled(cut, p.normal().fg(p.muted)));
        }
    }
    if let (Some(pct), Some(ctx_text)) = (ctx_pct, ctx_text) {
        let rem = max_width.saturating_sub(used_w);
        if rem >= 3 {
            let ctx_style = if pct > 85 {
                p.normal().fg(p.amber())
            } else {
                p.normal().fg(p.muted)
            };
            spans.push(Span::styled(fit(&ctx_text, rem), ctx_style));
        }
    }
    spans
}

pub fn draw_footer(ui: &Ui, frame: &mut Frame<'_>, area: Rect) {
    let p = ui.palette;
    let inner = inner(area);
    let warning_rows = if ui.bypass_permissions {
        cells::wrap(BYPASS_INDICATOR, usize::from(warning_area(area).width)).len()
    } else {
        0
    };
    let rows = super::footer(ui, usize::from(inner.width));
    frame.render_widget(Clear, area);
    let style = p.normal().fg(if ui.mail_recovery.error(ui.mail_attention) {
        p.bad
    } else {
        p.muted
    });
    if !rows[0].is_empty() && warning_rows < usize::from(area.height) {
        frame.render_widget(
            Paragraph::new(rows[0].as_str()).style(style),
            Rect { height: 1, ..inner },
        );
    }
    if warning_rows <= 1 && inner.height > u16::from(!rows[0].is_empty()) {
        let bottom = Rect {
            y: inner.bottom().saturating_sub(1),
            height: 1,
            ..inner
        };
        let avail = usize::from(bottom.width).saturating_sub(if warning_rows == 1 {
            cells::cells(BYPASS_INDICATOR) + 2
        } else {
            0
        });
        let total_width = usize::from(area.width);
        let right = right_status(ui, avail, total_width);
        let right_w: usize = right.iter().map(|s| cells::cells(s.content.as_ref())).sum();
        let mut line_spans: Vec<Span<'static>> = Vec::new();
        if avail > right_w + 3 {
            let left_max = avail.saturating_sub(right_w + 2);
            let left = left_identity(ui, left_max, total_width);
            let left_w: usize = left.iter().map(|s| cells::cells(s.content.as_ref())).sum();
            line_spans.extend(left);
            let gap = avail.saturating_sub(left_w + right_w);
            if gap > 0 {
                line_spans.push(Span::styled(" ".repeat(gap), p.normal()));
            }
        }
        line_spans.extend(right);
        frame.render_widget(
            Paragraph::new(Line::from(line_spans)).style(p.normal()),
            bottom,
        );
    }
    draw_bypass(ui, frame, area);
}

pub fn draw_bypass(ui: &Ui, frame: &mut Frame<'_>, area: Rect) {
    if !ui.bypass_permissions || area.is_empty() {
        return;
    }
    let area = warning_area(area);
    let rows = cells::wrap(BYPASS_INDICATOR, usize::from(area.width));
    let height = (rows.len() as u16).min(area.height);
    let width = rows.iter().map(|row| cells::cells(row)).max().unwrap_or(0) as u16;
    frame.render_widget(
        Paragraph::new(rows.join("\n"))
            .alignment(Alignment::Right)
            .style(ui.palette.normal().fg(ui.palette.bad)),
        Rect {
            x: area.right().saturating_sub(width),
            y: area.bottom().saturating_sub(height),
            width,
            height,
        },
    );
}
