//! Sheet 7 inline helper cards for `spawn_agent` and filtering of internal
//! orchestration calls (`wait_agent`, `list_agents`, `interrupt_agent`, `followup_task`).
use super::*;
use crate::transcript::markdown::literal;
use grapt_client::cells::{cells, cut};

const HIDDEN_AGENT_TOOLS: &[&str] = &[
    "wait_agent",
    "list_agents",
    "interrupt_agent",
    "followup_task",
];

pub(super) fn is_agent_card(slice: &Slice) -> bool {
    slice.kind == SliceKind::Tool
        && slice
            .tool_summary
            .as_ref()
            .is_some_and(|tool| tool.name == "spawn_agent")
}

/// Internal agent orchestration calls stay hidden when collapsed unless they
/// failed, so the transcript shows helper cards rather than `Calling wait_agent`.
pub(super) fn is_hidden_agent_call(slice: &Slice) -> bool {
    slice.kind == SliceKind::Tool
        && slice.tool_phase != Some(ToolPhase::Error)
        && slice
            .tool_summary
            .as_ref()
            .is_some_and(|tool| HIDDEN_AGENT_TOOLS.contains(&tool.name.as_str()))
}

struct ParsedHelper {
    name: String,
    task: String,
    result_line: Option<String>,
    error_line: Option<String>,
}

fn extract_field(text: &str, key: &str) -> Option<String> {
    let prefix = format!("  {key} ");
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if let Some(rest) = line.strip_prefix(&prefix) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
            for next in lines.by_ref() {
                let t = next.trim();
                if !t.is_empty() {
                    return Some(t.to_owned());
                }
            }
        }
    }
    None
}

fn parse_helper(slice: &Slice) -> ParsedHelper {
    let task_name = extract_field(&slice.text, "task_name")
        .or_else(|| extract_field(&slice.text, "agent_type"))
        .unwrap_or_else(|| "helper".to_owned());
    let name = literal(&task_name).replace(['\n', '\t'], " ");
    let raw_task = extract_field(&slice.text, "message")
        .or_else(|| {
            slice
                .tool_summary
                .as_ref()
                .map(|t| t.argument.clone())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();
    let task = literal(&raw_task).replace(['\n', '\t'], " ");
    let error_line = if slice.tool_phase == Some(ToolPhase::Error) {
        slice
            .tool_summary
            .as_ref()
            .and_then(|t| t.error.clone())
            .or_else(|| extract_field(&slice.text, "error"))
            .map(|e| literal(&e).replace(['\n', '\t'], " "))
            .filter(|e| !e.trim().is_empty())
    } else {
        None
    };
    let result_line = if slice.tool_phase == Some(ToolPhase::Completed) {
        extract_result_line(slice)
    } else {
        None
    };
    ParsedHelper {
        name,
        task,
        result_line,
        error_line,
    }
}

fn extract_result_line(slice: &Slice) -> Option<String> {
    let raw = extract_field(&slice.text, "output")?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        for key in ["summary", "result", "final_message", "message"] {
            if let Some(s) = value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(literal(s).replace(['\n', '\t'], " "));
            }
        }
        // Skip bare spawn acknowledgment JSON (`{"agent_id":"...","status":"..."}`).
        return None;
    }
    if trimmed.starts_with('{') && trimmed.contains("agent_id") {
        return None;
    }
    Some(literal(trimmed).replace(['\n', '\t'], " "))
}

fn format_duration(ms: u64) -> String {
    let secs = ms / 1000;
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs / 60) % 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

pub(super) fn rows(slice: &Slice, width: u16, p: Palette) -> Vec<Line<'static>> {
    let width = usize::from(width);
    if width == 0 {
        return vec![Line::default()];
    }
    let helper = parse_helper(slice);
    let (dot_color, status_text, status_color) = match slice.tool_phase {
        Some(ToolPhase::Streaming | ToolPhase::Running) => (p.accent, "working", p.faint()),
        Some(ToolPhase::Completed) => (p.good, "done", p.faint()),
        Some(ToolPhase::Error) => (p.bad, "failed", p.bad),
        None => (p.faint(), "idle", p.faint()),
    };
    let elapsed = slice
        .tool_summary
        .as_ref()
        .and_then(|t| t.duration_ms)
        .filter(|&ms| ms >= 1000)
        .map(format_duration);
    let tail = match elapsed {
        Some(time) => format!("  {status_text} · {time}"),
        None => format!("  {status_text}"),
    };
    let mut spans = vec![
        Span::styled("● ", p.normal().fg(dot_color)),
        Span::styled("Agent ", p.normal().fg(p.text).add_modifier(Modifier::BOLD)),
    ];
    let mut used = 8usize; // "● Agent "
    let tail_w = cells(&tail);
    let name_budget = width.saturating_sub(used + tail_w).max(4);
    let name_fit = cut(&helper.name, name_budget.min(28));
    used += cells(&name_fit);
    spans.push(Span::styled(name_fit, p.normal().fg(p.slate())));

    if !helper.task.is_empty() {
        let task_budget = width.saturating_sub(used + tail_w + 2);
        if task_budget >= 4 {
            let task_fit = cut(&helper.task, task_budget);
            used += 2 + cells(&task_fit);
            spans.push(Span::styled(format!("  {task_fit}"), p.normal().fg(p.text)));
        }
    }
    if used + tail_w <= width {
        spans.push(Span::styled("  ", p.normal()));
        spans.push(Span::styled(status_text, p.normal().fg(status_color)));
        if let Some(time) = tail.strip_prefix(&format!("  {status_text}")) {
            if !time.is_empty() {
                spans.push(Span::styled(time.to_owned(), p.normal().fg(p.faint())));
            }
        }
    }
    let mut out = vec![Line::from(spans)];

    if let Some(err) = helper.error_line {
        let body_w = width.saturating_sub(4);
        if body_w > 0 {
            out.push(Line::from(vec![
                Span::styled("  │ ", p.normal().fg(p.faint())),
                Span::styled(cut(&err, body_w), p.normal().fg(p.bad)),
            ]));
        }
    } else if let Some(res) = helper.result_line {
        let body_w = width.saturating_sub(4);
        if body_w > 0 {
            out.push(Line::from(vec![
                Span::styled("  │ ", p.normal().fg(p.faint())),
                Span::styled(cut(&res, body_w), p.normal().fg(p.muted)),
            ]));
        }
    }
    out
}

impl Transcript {
    pub(super) fn agent_cell(&mut self, index: usize, width: u16, palette: Palette) -> bool {
        if !is_agent_card(&self.cells[index].slice) || self.cells[index].expanded {
            return false;
        }
        self.paint_epoch = self.paint_epoch.saturating_add(1);
        let rendered = rows(&self.cells[index].slice, width, palette);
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_client::{wire::*, Bounds, SessionView};

    fn slice_for(tool: DurableTool) -> Result<Slice, Box<dyn std::error::Error>> {
        let mut view = SessionView::new(&session_id("ses_agent_test")?);
        view.apply_durable(
            &DurableMessage::Assistant {
                items: vec![MessageItem::Tool(tool)],
                finish: None,
                error: None,
                usage: None,
                cache: Box::default(),
                footer: None,
            },
            Bounds::PRODUCTION,
        )?;
        Ok(view.slices.pop().ok_or("missing slice")?)
    }

    #[test]
    fn spawn_agent_renders_sheet7_card_for_working_done_and_failed(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let p = Palette::new(false);
        let running = slice_for(DurableTool {
            duration_ms: Some(25_000),
            id: tool_call_id("call_spawn_1")?,
            name: "spawn_agent".into(),
            state: DurableToolState::Running {
                input: serde_json::json!({
                    "task_name": "reviewer",
                    "message": "Review Composer.tsx for bugs"
                })
                .to_string(),
            },
            progress: Vec::new(),
        })?;
        assert!(is_agent_card(&running));
        let lines = rows(&running, 100, p);
        let plain: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(plain.contains("Agent reviewer"));
        assert!(plain.contains("Review Composer.tsx for bugs"));
        assert!(plain.contains("working · 25s"));
        assert_eq!(lines[0].spans[0].style.fg, Some(p.accent));

        let failed = slice_for(DurableTool {
            duration_ms: Some(38_000),
            id: tool_call_id("call_spawn_2")?,
            name: "spawn_agent".into(),
            state: DurableToolState::Error {
                input: serde_json::json!({
                    "task_name": "worker",
                    "message": "Write a demo file"
                })
                .to_string(),
                output: None,
                error: DurableError {
                    kind: "edit_failed".into(),
                    message: "Edit not applied: the text to replace was not found.".into(),
                },
            },
            progress: Vec::new(),
        })?;
        let lines = rows(&failed, 100, p);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].spans[0].style.fg, Some(p.bad));
        let err_line: String = lines[1].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(err_line.contains("Edit not applied"));
        Ok(())
    }

    #[test]
    fn internal_agent_calls_hide_when_ok_but_surface_on_error(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let wait_ok = slice_for(DurableTool {
            duration_ms: Some(5_000),
            id: tool_call_id("call_wait_1")?,
            name: "wait_agent".into(),
            state: DurableToolState::Running { input: "{}".into() },
            progress: Vec::new(),
        })?;
        assert!(is_hidden_agent_call(&wait_ok));

        let wait_err = slice_for(DurableTool {
            duration_ms: Some(5_000),
            id: tool_call_id("call_wait_2")?,
            name: "wait_agent".into(),
            state: DurableToolState::Error {
                input: "{}".into(),
                output: None,
                error: DurableError {
                    kind: "timeout".into(),
                    message: "timed out".into(),
                },
            },
            progress: Vec::new(),
        })?;
        assert!(!is_hidden_agent_call(&wait_err));
        Ok(())
    }

    #[test]
    fn agent_step_names_the_helper_in_slate() -> Result<(), Box<dyn std::error::Error>> {
        let running = slice_for(DurableTool {
            duration_ms: Some(1_000),
            id: tool_call_id("call_spawn_slate")?,
            name: "spawn_agent".into(),
            state: DurableToolState::Running {
                input: serde_json::json!({"task_name": "reviewer", "message": "Review"})
                    .to_string(),
            },
            progress: Vec::new(),
        })?;
        for (light, slate) in [
            (false, ratatui::style::Color::Rgb(0xB9, 0xA1, 0xCF)),
            (true, ratatui::style::Color::Rgb(0x7A, 0x5A, 0x8A)),
        ] {
            let p = Palette::new(light);
            assert_eq!(p.slate(), slate);
            let lines = rows(&running, 100, p);
            let name = lines[0]
                .spans
                .iter()
                .find(|span| span.content == "reviewer")
                .ok_or("no helper name span")?;
            assert_eq!(name.style.fg, Some(slate));
        }
        Ok(())
    }
}
