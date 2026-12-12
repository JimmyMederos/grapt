// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// . Modified by Grapt: reserve
// the right edge for the effective bypass warning, wrapping before clipping.
use super::{cells, fit, inner, Frame, Rect, Ui};
use crate::transcript::markdown::literal;
use grapt_client::{preset::BYPASS_INDICATOR, wire::Spelled};
use ratatui::{
    layout::Alignment,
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

fn mode_label(ui: &Ui) -> String {
    let current = ui.agents.iter().find(|agent| agent.current);
    let seat = super::title(&ui.title);
    let agent = seat
        .strip_suffix(" · seat")
        .or_else(|| current.and_then(|agent| agent.display_name.as_deref()))
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("default"));
    match agent {
        Some(name) => literal(name).replace('\n', " "),
        None => "auto".to_owned(),
    }
}

fn right_status(ui: &Ui, max_width: usize) -> Vec<Span<'static>> {
    let p = ui.palette;
    if max_width == 0 {
        return Vec::new();
    }
    let mode = mode_label(ui);
    let mut rest = String::new();
    if let Some(model) = &ui.model {
        let id = literal(model.id.spelled()).replace('\n', " ");
        rest.push_str(" · ");
        rest.push_str(&id);
        let effort = model
            .variant
            .as_ref()
            .or(model.default_effort.as_ref())
            .map(|e| literal(e.spelled()).replace('\n', " "));
        if let Some(effort) = effort {
            rest.push_str(" · ");
            rest.push_str(&effort);
        }
    }
    let current = ui.agents.iter().find(|agent| agent.current);
    if let Some(agent) = current {
        if agent.context.error.is_none() {
            if let Some((used, capacity)) = agent.context.used.zip(agent.context.capacity) {
                if capacity > 0 && used > 0 {
                    let pct = (u128::from(used) * 100 / u128::from(capacity)).min(100);
                    rest.push_str(&format!(" · {pct}% context"));
                }
            }
        }
    }
    let mode_text = fit(&mode, max_width);
    let mode_w = cells::cells(&mode_text);
    let mut spans = vec![Span::styled(mode_text, p.normal().fg(p.accent))];
    let rem = max_width.saturating_sub(mode_w);
    if !rest.is_empty() && rem >= 4 {
        spans.push(Span::styled(fit(&rest, rem), p.normal().fg(p.muted)));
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
        let left_hint = if ui.running() {
            "enter to queue · ? shortcuts"
        } else {
            "? shortcuts"
        };
        let right = right_status(ui, avail);
        let right_w: usize = right.iter().map(|s| cells::cells(s.content.as_ref())).sum();
        let mut line_spans: Vec<Span<'static>> = Vec::new();
        if avail > right_w + 3 {
            let left_max = avail.saturating_sub(right_w + 2);
            let left = fit(left_hint, left_max);
            let left_w = cells::cells(&left);
            line_spans.push(Span::styled(left, p.normal().fg(p.muted)));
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
