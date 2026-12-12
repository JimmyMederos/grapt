//! Sheet 9 conversation image cards for `view_image`: clean one-line step
//! (`● View <filename>  <dims> · ctrl+o to show`) with zero blocky fallback.
use super::*;
use crate::transcript::markdown::literal;
use grapt_client::cells::{cells, cut};

pub(super) fn is_image_card(slice: &Slice) -> bool {
    slice.kind == SliceKind::Tool
        && slice.tool_phase != Some(ToolPhase::Error)
        && slice
            .tool_summary
            .as_ref()
            .is_some_and(|tool| tool.name == "view_image")
}

fn extract_field(text: &str, key: &str) -> Option<String> {
    let prefix = format!("  {key} ");
    text.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn short_name(path: &str) -> String {
    let clean = literal(path).replace(['\n', '\t'], " ");
    clean
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(&clean)
        .to_owned()
}

fn extract_dims(text: &str) -> Option<String> {
    let out = extract_field(text, "output")?;
    for tok in out.split_whitespace() {
        let lower = tok.to_lowercase();
        if let Some((w, h)) = lower.split_once('x').or_else(|| lower.split_once('×')) {
            if !w.is_empty()
                && !h.is_empty()
                && w.bytes().all(|b| b.is_ascii_digit())
                && h.bytes().all(|b| b.is_ascii_digit())
            {
                return Some(format!("{w}×{h}"));
            }
        }
    }
    None
}

pub(super) fn rows(slice: &Slice, width: u16, p: Palette) -> Vec<Line<'static>> {
    let width = usize::from(width);
    if width == 0 {
        return vec![Line::default()];
    }
    let path = extract_field(&slice.text, "path")
        .or_else(|| {
            slice
                .tool_summary
                .as_ref()
                .map(|t| t.argument.clone())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "image".to_owned());
    let name = short_name(&path);
    let dims = extract_dims(&slice.text);
    let meta = match (slice.tool_phase, dims) {
        (Some(ToolPhase::Streaming | ToolPhase::Running), _) => "  loading…".to_owned(),
        (_, Some(d)) => format!("  {d} · ctrl+o to show"),
        (_, None) => "  ctrl+o to show".to_owned(),
    };
    let mut spans = vec![
        Span::styled("● ", p.normal().fg(p.faint())),
        Span::styled("View ", p.normal().fg(p.text).add_modifier(Modifier::BOLD)),
    ];
    let used = 7usize; // "● View "
    let meta_w = cells(&meta);
    let name_budget = width.saturating_sub(used + meta_w).max(4);
    let name_fit = cut(&name, name_budget);
    let name_w = cells(&name_fit);
    spans.push(Span::styled(name_fit, p.normal().fg(p.muted)));
    if used + name_w + meta_w <= width {
        spans.push(Span::styled(meta, p.normal().fg(p.faint())));
    }
    vec![Line::from(spans)]
}

impl Transcript {
    pub(super) fn image_cell(&mut self, index: usize, width: u16, palette: Palette) -> bool {
        if !is_image_card(&self.cells[index].slice) || self.cells[index].expanded {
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
    fn view_image_renders_clean_sheet9_one_liner_without_block_preview(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tool = DurableTool {
            duration_ms: None,
            id: tool_call_id("call_img_1")?,
            name: "view_image".into(),
            state: DurableToolState::Completed {
                input: serde_json::json!({
                    "path": "/workspace/pictures/screenshot.png",
                    "detail": "high"
                })
                .to_string(),
                output: "Viewed 2048x1152 image/png image.".into(),
            },
            progress: Vec::new(),
        };
        let mut view = SessionView::new(&session_id("ses_img_test")?);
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
        let slice = view.slices.pop().ok_or("missing slice")?;
        assert!(is_image_card(&slice));
        let lines = rows(&slice, 80, Palette::new(false));
        assert_eq!(lines.len(), 1, "must stay one line with no blocky preview");
        let text: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("● View screenshot.png"));
        assert!(text.contains("2048×1152"));
        assert!(text.contains("ctrl+o to show"));
        Ok(())
    }
}
