//! One subdued footer for a completed assistant reply. The optional completion
//! span is the seam for the execution owner's Worked/time text.
use crate::transcript::{markdown, palette::Palette};
use grapt_client::wire::{AssistantFooter, Spelled};
use ratatui::text::{Line, Span};

mod completion;

pub(crate) fn reply(footer: &AssistantFooter, width: u16, palette: Palette) -> Vec<Line<'static>> {
    lines(footer, width, palette, completion(footer, palette))
}

pub(crate) fn completion(footer: &AssistantFooter, palette: Palette) -> Option<Span<'static>> {
    completion::summary(
        footer.execution_started_ms,
        footer.completed_ms,
        footer.outcome.as_ref(),
    )
    .map(|text| Span::styled(text, palette.normal().fg(palette.faint())))
}

fn concise_usage(footer: &AssistantFooter) -> String {
    let mut parts = Vec::new();
    if let Some(warning) = footer.usage_warning {
        parts.push(format!(
            "Warning: provider usage {} is {}; answer preserved",
            warning.field_word(),
            warning.issue.word()
        ));
    }
    let model = footer.model.id().get().spelled();
    if !model.is_empty() {
        parts.push(model.to_owned());
    }
    if let Some(input) = footer.input {
        parts.push(format!("{} in", grapt_client::format::count(input)));
    }
    if let Some(output) = footer.output {
        parts.push(format!("{} out", grapt_client::format::count(output)));
    }
    if let (Some(input), Some(read)) = (footer.input, footer.cache_read) {
        if input > 0 && read > 0 && read <= input {
            let pct = (read as f64 / input as f64 * 100.0).round() as u64;
            parts.push(format!("{pct}% cached"));
        }
    }
    if let Some(cost) = footer
        .estimated_usd
        .filter(|cost| cost.is_finite() && *cost > 0.0)
    {
        if cost < 0.000001 {
            parts.push("<$0.000001".into());
        } else if cost < 0.01 {
            parts.push(format!("${cost:.4}"));
        } else {
            parts.push(format!("${cost:.2}"));
        }
    }
    parts.join(" · ")
}

pub fn lines(
    footer: &AssistantFooter,
    width: u16,
    palette: Palette,
    completion: Option<Span<'static>>,
) -> Vec<Line<'static>> {
    let style = palette.normal().fg(palette.faint());
    let mut spans = Vec::new();
    if let Some(completion) = completion {
        spans.push(completion);
    }
    let usage = markdown::literal(&concise_usage(footer));
    if !usage.is_empty() {
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", style));
        }
        spans.push(Span::styled(usage, style));
    }
    let indent = width.saturating_sub(1).min(2);
    let mut rows = markdown::wrap(vec![Line::from(spans)], width.saturating_sub(indent));
    for line in &mut rows {
        line.spans
            .insert(0, Span::styled(" ".repeat(indent as usize), style));
    }
    rows.push(Line::default());
    rows
}

#[cfg(test)]
mod tests;
