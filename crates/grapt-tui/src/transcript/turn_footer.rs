//! One subdued footer for a completed assistant reply. The optional completion
//! span is the seam for the execution owner's Worked/time text.
use crate::transcript::{markdown, palette::Palette};
use grapt_client::wire::{AssistantFooter, Spelled};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

mod completion;

pub(crate) fn reply(footer: &AssistantFooter, width: u16, palette: Palette) -> Vec<Line<'static>> {
    lines(footer, width, palette, completion(footer, palette))
}

/// The reply footer as painted, with its cached share focused or not.
pub(crate) fn painted(
    footer: &AssistantFooter,
    width: u16,
    palette: Palette,
    focused: bool,
) -> (Vec<Line<'static>>, Option<CachedAt>) {
    layout(footer, width, palette, completion(footer, palette), focused)
}

pub(crate) fn completion(footer: &AssistantFooter, palette: Palette) -> Option<Span<'static>> {
    completion::summary(
        footer.execution_started_ms,
        footer.completed_ms,
        footer.outcome.as_ref(),
    )
    .map(|text| Span::styled(text, palette.normal().fg(palette.muted)))
}

/// How much of a reply's input the provider served from its prompt cache.
/// A measured zero, a reply with no input, and a reply whose usage was not
/// reported are three different facts; only the first is `0%`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheShare {
    Measured {
        read: u64,
        input: u64,
    },
    NoInput,
    Unreported,
    /// The provider reported more cache reads than the input they were part
    /// of: no share can be drawn from that.
    Inconsistent {
        read: u64,
        input: u64,
    },
}

impl CacheShare {
    pub(crate) fn of(footer: &AssistantFooter) -> Self {
        match (footer.input, footer.cache_read) {
            (Some(input), Some(read)) if read > input => Self::Inconsistent { read, input },
            (Some(0), _) => Self::NoInput,
            (Some(input), Some(read)) => Self::Measured { read, input },
            (None, _) | (Some(_), None) => Self::Unreported,
        }
    }

    /// `98%`; never `0%` for a share above zero, nor `100%` below all.
    pub(crate) fn percent(self) -> Option<String> {
        let Self::Measured { read, input } = self else {
            return None;
        };
        let percent = if read == 0 {
            0
        } else if read == input {
            100
        } else {
            ((read as f64 / input as f64 * 100.0).round() as u64).clamp(1, 99)
        };
        Some(format!("{percent}%"))
    }
}

/// The left of the footer: time, then the reply's own token counts. The
/// active model lives in the status line; this reply's model is in details.
fn concise_usage(footer: &AssistantFooter) -> String {
    let mut parts = Vec::new();
    if let Some(warning) = footer.usage_warning {
        parts.push(format!(
            "Warning: provider usage {} is {}; answer preserved",
            warning.field_word(),
            warning.issue.word()
        ));
    }
    if let Some(input) = footer.input {
        parts.push(format!("{} in", grapt_client::format::count(input)));
    }
    if let Some(output) = footer.output {
        parts.push(format!("{} out", grapt_client::format::count(output)));
    }
    parts.join(" · ")
}

/// Where a footer's `98% cached` sits: its row, and its columns from the
/// footer's left edge. Clicking there opens this reply's details.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CachedAt {
    pub row: usize,
    pub columns: std::ops::Range<u16>,
}

pub fn lines(
    footer: &AssistantFooter,
    width: u16,
    palette: Palette,
    completion: Option<Span<'static>>,
) -> Vec<Line<'static>> {
    layout(footer, width, palette, completion, false).0
}

/// The footer rows, and where its cached share sits when it shows one.
pub(crate) fn layout(
    footer: &AssistantFooter,
    width: u16,
    palette: Palette,
    completion: Option<Span<'static>>,
    focused: bool,
) -> (Vec<Line<'static>>, Option<CachedAt>) {
    let style = palette.normal().fg(palette.muted);
    let mut spans = Vec::new();
    if let Some(completion) = completion {
        spans.push(completion);
    }
    let usage = concise_usage(footer);
    let usage = markdown::literal(&usage);
    if !usage.is_empty() {
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", style));
        }
        spans.push(Span::styled(usage, style));
    }
    let indent = width.saturating_sub(1).min(2);
    let inner = width.saturating_sub(indent);
    let mut rows = if spans.is_empty() {
        Vec::new()
    } else {
        markdown::wrap(vec![Line::from(spans)], inner)
    };
    let mut cached = None;
    if let Some(percent) = CacheShare::of(footer).percent() {
        let text = format!("{percent} cached");
        let cells = text.width();
        let mut chip = palette
            .normal()
            .fg(palette.slate())
            .add_modifier(Modifier::BOLD);
        if focused {
            chip = chip.add_modifier(Modifier::UNDERLINED);
        }
        if cells <= usize::from(inner) {
            // Flush right on the last row when it has room beside the text;
            // otherwise on a row of its own.
            let last = rows.last().map_or(usize::MAX, Line::width);
            if last.saturating_add(2 + cells) > usize::from(inner) {
                rows.push(Line::default());
            }
            let row = rows.len() - 1;
            let used = rows[row].width();
            let gap = usize::from(inner) - used - cells;
            rows[row].spans.push(Span::styled(" ".repeat(gap), style));
            rows[row].spans.push(Span::styled(text, chip));
            let start = indent + u16::try_from(usize::from(inner) - cells).unwrap_or(0);
            cached = Some(CachedAt {
                row,
                columns: start..start + u16::try_from(cells).unwrap_or(0),
            });
        }
    }
    for line in &mut rows {
        line.spans
            .insert(0, Span::styled(" ".repeat(indent as usize), style));
    }
    rows.push(Line::default());
    (rows, cached)
}

/// This reply's own request details, pinned to its message: its model, time,
/// counts and cache share as recorded, never the latest request's.
pub(crate) fn details(footer: &AssistantFooter) -> Vec<String> {
    let model = format!(
        "{}/{}",
        footer.model.provider_id().get().spelled(),
        footer.model.id().get().spelled()
    );
    let tokens = |value: Option<u64>| {
        value.map_or_else(
            || "not reported".to_owned(),
            |value| format!("{} tokens", grapt_client::format::count(value)),
        )
    };
    let cache = match CacheShare::of(footer) {
        CacheShare::Measured { read, input } => format!(
            "{} of {} input tokens read from cache · {} cached",
            read,
            input,
            CacheShare::Measured { read, input }
                .percent()
                .unwrap_or_default()
        ),
        CacheShare::NoInput => "no input tokens, so no cache share".into(),
        CacheShare::Unreported => "not reported for this reply".into(),
        CacheShare::Inconsistent { read, input } => format!(
            "provider reported more cached than total input ({read} cached of {input} input)"
        ),
    };
    let cost = footer
        .estimated_usd
        .filter(|cost| cost.is_finite() && *cost >= 0.0)
        .map_or_else(
            || "unavailable".to_owned(),
            |cost| {
                if cost > 0.0 && cost < 0.000001 {
                    "<$0.000001 USD estimated".into()
                } else {
                    format!("${cost:.6} USD estimated")
                }
            },
        );
    let mut rows = vec![
        "Reply details".to_owned(),
        String::new(),
        format!("Message      {}", footer.message.spelled()),
        format!("Model        {model}"),
    ];
    if let Some(completed) = completion::summary(
        footer.execution_started_ms,
        footer.completed_ms,
        footer.outcome.as_ref(),
    ) {
        rows.push(format!("Completed    {completed}"));
    }
    rows.extend([
        format!("Input        {}", tokens(footer.input)),
        format!("Output       {}", tokens(footer.output)),
        format!("Cache reads  {cache}"),
        format!("Cost         {cost}"),
    ]);
    if let Some(warning) = footer.usage_warning {
        rows.push(format!(
            "Warning      provider usage {} is {}; answer preserved",
            warning.field_word(),
            warning.issue.word()
        ));
    }
    rows
}

#[cfg(test)]
mod tests;
