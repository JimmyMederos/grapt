//! Sheet 3 Plan panel: renders `update_plan` checklists cleanly without a tool box.
use super::*;
use unicode_width::UnicodeWidthStr;

pub(super) fn is_plan(slice: &Slice) -> bool {
    slice.kind == SliceKind::Tool
        && slice
            .tool_summary
            .as_ref()
            .is_some_and(|tool| tool.name == "update_plan")
        && (slice.text.starts_with("Plan updated") || slice.text.starts_with("Plan cleared"))
}

pub(super) fn rows(slice: &Slice, width: u16, palette: Palette) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![Line::default()];
    }
    let mut lines_iter = slice.text.split('\n');
    let first = lines_iter.next().unwrap_or("Plan");
    let mut out = Vec::new();
    let heading_tail = if first == "Plan cleared" {
        Some(" · cleared")
    } else {
        first.strip_prefix("Plan updated")
    };
    let mut header = vec![Span::styled(
        "Plan",
        palette
            .normal()
            .fg(palette.text)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(tail) = heading_tail.filter(|t| !t.is_empty()) {
        header.push(Span::styled(
            tool_groups::fit(&markdown::literal(tail), width.saturating_sub(4)),
            palette.normal().fg(palette.muted),
        ));
    }
    out.push(Line::from(header));

    for raw in lines_iter {
        let trimmed = raw.strip_prefix("  ").unwrap_or(raw);
        if let Some(step) = trimmed.strip_prefix("[x] ") {
            push_step(
                &mut out,
                "✓ ",
                palette.normal().fg(palette.good),
                step,
                palette.normal().fg(palette.muted),
                width,
                palette,
            );
        } else if let Some(step) = trimmed.strip_prefix("[>] ") {
            push_step(
                &mut out,
                "› ",
                palette.normal().fg(palette.accent),
                step,
                palette
                    .normal()
                    .fg(palette.text)
                    .add_modifier(Modifier::BOLD),
                width,
                palette,
            );
        } else if let Some(step) = trimmed.strip_prefix("[ ] ") {
            push_step(
                &mut out,
                "○ ",
                palette.normal().fg(palette.faint()),
                step,
                palette.normal().fg(palette.muted),
                width,
                palette,
            );
        } else if !trimmed.trim().is_empty() {
            let avail = width.saturating_sub(2).max(1);
            let wrapped = markdown::wrap(
                vec![Line::styled(
                    markdown::literal(trimmed),
                    palette.normal().fg(palette.muted),
                )],
                avail,
            );
            for line in wrapped {
                let mut spans = vec![Span::styled("  ", palette.normal())];
                spans.extend(line.spans);
                out.push(Line::from(spans));
            }
        }
    }
    out.push(Line::default());
    out
}

fn push_step(
    out: &mut Vec<Line<'static>>,
    glyph: &'static str,
    glyph_style: ratatui::style::Style,
    step: &str,
    text_style: ratatui::style::Style,
    width: u16,
    palette: Palette,
) {
    let prefix_w = 2 + glyph.width();
    let avail = usize::from(width).saturating_sub(prefix_w).max(1) as u16;
    let wrapped = markdown::wrap(
        vec![Line::styled(markdown::literal(step), text_style)],
        avail,
    );
    let cont = " ".repeat(prefix_w);
    for (idx, line) in wrapped.into_iter().enumerate() {
        let mut spans = Vec::with_capacity(line.spans.len() + 2);
        if idx == 0 {
            spans.push(Span::styled("  ", palette.normal()));
            spans.push(Span::styled(glyph, glyph_style));
        } else {
            spans.push(Span::styled(cont.clone(), palette.normal()));
        }
        spans.extend(line.spans);
        out.push(Line::from(spans));
    }
}

impl Transcript {
    pub(super) fn plan_cell(&mut self, index: usize, width: u16, palette: Palette) -> bool {
        if !is_plan(&self.cells[index].slice) {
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

    #[test]
    fn update_plan_renders_sheet3_checklist_glyphs_without_collapsing_into_tool_group(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tool = DurableTool {
            duration_ms: None,
            id: tool_call_id("call_plan_sheet3")?,
            name: "update_plan".into(),
            state: DurableToolState::Completed {
                input: serde_json::json!({
                    "explanation": "Driving TUI checklist",
                    "plan": [
                        {"step": "Create fixture", "status": "completed"},
                        {"step": "Render markdown", "status": "in_progress"},
                        {"step": "Verify output", "status": "pending"}
                    ]
                })
                .to_string(),
                output: "Plan updated".into(),
            },
            progress: Vec::new(),
        };
        let mut view = SessionView::new(&session_id("ses_plan_00001")?);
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
        let mut transcript = Transcript::new();
        transcript.update(true, 0, view.slices);
        let p = Palette::new(false);
        let lines = transcript.visible(80, 20, p);
        let text = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Plan · 1/3 complete"), "{text}");
        assert!(text.contains("Driving TUI checklist"), "{text}");
        assert!(text.contains("✓ Create fixture"), "{text}");
        assert!(text.contains("› Render markdown"), "{text}");
        assert!(text.contains("○ Verify output"), "{text}");
        assert!(
            !text.contains("[x]") && !text.contains("[>]") && !text.contains("[ ]"),
            "raw ASCII brackets must not appear: {text}"
        );
        assert_eq!(transcript.height(0, 80), lines.len());
        Ok(())
    }
}
