//! The rows of each F4 tab, from the context the pane was given.
mod cache;
mod overview;
mod stats;

pub(super) use cache::cache;
pub(super) use overview::usage;
pub(super) use stats::stats;

use super::report::{self, Reading, UsageHistory};
use super::Context;
use crate::transcript::{markdown::literal, palette::Palette, turn_footer::CacheShare};
use grapt_client::cells::{cells, cut};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

fn split(left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let used = |spans: &[Span<'static>]| spans.iter().map(|s| cells(&s.content)).sum::<usize>();
    let (l, r) = (used(&left), used(&right));
    let mut spans = left;
    if l + 1 + r <= width {
        spans.push(Span::raw(" ".repeat(width - l - r)));
        spans.extend(right);
    }
    Line::from(spans)
}

fn bold(text: impl Into<String>, p: Palette) -> Span<'static> {
    Span::styled(text.into(), p.normal().add_modifier(Modifier::BOLD))
}

fn muted(text: impl Into<String>, p: Palette) -> Span<'static> {
    Span::styled(text.into(), p.normal().fg(p.muted))
}

fn slate(text: impl Into<String>, p: Palette) -> Span<'static> {
    Span::styled(text.into(), p.normal().fg(p.slate()))
}

fn pick(p: Palette) -> Span<'static> {
    Span::styled("› ", p.normal().fg(p.accent).add_modifier(Modifier::BOLD))
}

fn kv(key: &str, value: String, width: usize, p: Palette) -> Line<'static> {
    let value = cut(
        &literal(&value).replace('\n', " "),
        width.saturating_sub(14),
    );
    Line::from(vec![muted(format!("{key:<13} "), p), Span::raw(value)])
}

pub(crate) fn tokens(count: u64) -> String {
    grapt_client::format::count(count)
}

fn share(share: CacheShare) -> String {
    match share {
        CacheShare::Measured { read, input } => format!(
            "{} cached",
            CacheShare::Measured { read, input }
                .percent()
                .unwrap_or_default()
        ),
        CacheShare::NoInput => "no input".into(),
        CacheShare::Unreported => "cache not reported".into(),
        CacheShare::Inconsistent { .. } => "cache reads exceed input".into(),
    }
}

/// Shown when no usage across sessions is recorded, or none could be read.
const NO_HISTORY: &str = "No multi-day usage history on this device yet.";

/// The history to chart, or what to say instead: still reading, why the
/// read failed, or that there is none.
fn history<'a>(context: &Context<'a>, p: Palette) -> Result<&'a UsageHistory, Line<'static>> {
    match (context.history, context.reading) {
        (Some(history), _) if !history.days.is_empty() => Ok(history),
        (None, Reading::Pending) => Err(muted("Reading usage history…", p).into()),
        (None, Reading::Failed(reason)) => {
            Err(muted(format!("Usage history unavailable: {reason}"), p).into())
        }
        _ => Err(muted(NO_HISTORY, p).into()),
    }
}

/// UTC days, and what the read could not see.
fn coverage(history: &UsageHistory, p: Palette) -> Line<'static> {
    let mut words = vec!["UTC days".to_owned()];
    words.extend(history.coverage.gaps());
    muted(words.join(" · "), p).into()
}

fn label(date: chrono::NaiveDate) -> String {
    date.format("%a %b %-d").to_string()
}

pub(super) fn status(context: &Context<'_>, width: usize, p: Palette) -> Vec<Line<'static>> {
    let mut rows = vec![bold("Session", p).into()];
    for (key, value) in &context.status {
        rows.push(kv(key, value.clone(), width, p));
    }
    let totals = report::total(&context.replies);
    rows.push(Line::default());
    rows.push(split(
        vec![slate("u Session usage", p), pick(p)],
        vec![muted(
            format!(
                "{} in · {} out",
                tokens(totals.input),
                tokens(totals.output)
            ),
            p,
        )],
        width,
    ));
    rows.push(split(
        vec![slate("c Cache reads", p), pick(p)],
        vec![muted(share(totals.share()), p)],
        width,
    ));
    rows.push(split(
        vec![muted("Estimated API cost", p)],
        vec![bold(totals.cost(), p)],
        width,
    ));
    rows.push(Line::default());
    rows.push(bold("Details", p).into());
    if let Some(policy) = context.policy {
        for line in grapt_client::cells::wrap(&literal(policy).replace('\n', " "), width.max(1)) {
            rows.push(muted(line, p).into());
        }
    }
    rows.extend(
        context
            .snapshot
            .lines(width.max(1))
            .into_iter()
            .map(Line::from),
    );
    rows
}

pub(super) fn config(
    picker: &crate::settings::Picker,
    values: crate::settings::Values,
    width: usize,
    p: Palette,
) -> Vec<Line<'static>> {
    let mut rows = vec![Line::from(vec![
        Span::styled("/ ", p.normal().fg(p.accent)),
        if picker.query.is_empty() {
            muted("Search settings", p)
        } else {
            Span::raw(literal(&picker.query).into_owned())
        },
    ])];
    let entries = picker.entries();
    if entries.is_empty() {
        rows.push(muted("No matching settings. Esc clears the search.", p).into());
    }
    let mut group = "";
    for (index, setting) in entries.iter().enumerate() {
        let (name, about) = setting
            .description()
            .split_once(" · ")
            .unwrap_or(("Other", setting.description()));
        if name != group {
            rows.push(Line::default());
            rows.push(slate(name, p).into());
            group = name;
        }
        let chosen = index == picker.cursor;
        let lead = if chosen { pick(p) } else { Span::raw("  ") };
        rows.push(split(
            vec![lead, Span::raw(setting.title())],
            vec![bold(setting.value(values), p)],
            width,
        ));
        if chosen {
            rows.push(muted(format!("  {about}"), p).into());
        }
    }
    match &picker.notice {
        Some(crate::settings::Notice::Saved(title)) => {
            rows.push(Span::styled(format!("{title} saved"), p.normal().fg(p.good)).into());
        }
        Some(crate::settings::Notice::Failed(reason)) => {
            rows.push(Span::styled(reason.clone(), p.normal().fg(p.bad)).into());
        }
        None => {}
    }
    // Privacy is a note, not a setting: a hairline sets it apart below them.
    let rule = Span::styled("─".repeat(width), p.normal().fg(p.faint()));
    rows.extend([Line::default(), rule.into()]);
    for note in [
        "Privacy · usage history stays on this machine, read-only",
        "Grapt sends no usage, analytics or diagnostics anywhere.",
    ] {
        rows.push(muted(note, p).into());
    }
    rows
}
