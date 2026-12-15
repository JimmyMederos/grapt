//! The Stats tab: 26-week activity grid and daily input/output metrics.
use super::{bold, coverage, history, label, muted, pick, slate, split, tokens};
use crate::transcript::{markdown::literal, palette::Palette};
use crate::usage::report::{self, Calls, Day};
use crate::usage::{Context, Pane, ACTIVITY_DAYS};
use grapt_client::cells::cut;
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

pub(in crate::usage) fn stats(
    pane: &Pane,
    context: &Context<'_>,
    width: usize,
    p: Palette,
) -> Vec<Line<'static>> {
    let styles = io_styles(pane.output, p);
    let mut rows = vec![split(
        vec![bold("Activity", p), muted(" · 26 weeks · this device", p)],
        vec![muted(
            if pane.output {
                "Input [Output]"
            } else {
                "[Input] Output"
            },
            p,
        )],
        width,
    )];
    let history = match history(context, p) {
        Ok(history) => history,
        Err(note) => {
            rows.push(note);
            return rows;
        }
    };
    let span = history.range(ACTIVITY_DAYS);
    if span.is_empty() {
        rows.push(muted("No activity recorded on this device yet.", p).into());
        return rows;
    }
    let metric = |calls: &Calls| {
        if pane.output {
            calls.output
        } else {
            calls.input()
        }
    };
    rows.extend(grid(&span, pane.day, &metric, p));
    let selected = span.len().saturating_sub(1 + pane.day as usize);
    if let Some((date, day)) = span.get(selected) {
        let detail = match day {
            Day::Recorded(calls) => in_out(calls, styles, p),
            Day::Quiet => vec![muted("0 calls", p)],
            Day::NoRecords => vec![muted("No records", p)],
        };
        rows.push(Line::from(
            [
                vec![pick(p), bold(label(*date), p), muted(" · ", p)],
                detail,
            ]
            .concat(),
        ));
    }
    let total = report::sum(&span);
    let active = span
        .iter()
        .filter(|(_, day)| matches!(day, Day::Recorded(_)))
        .count();
    rows.push(Line::default());
    rows.push(split(
        vec![bold("All models", p)],
        in_out(&total, styles, p),
        width,
    ));
    rows.push(split(
        vec![muted("Active days", p)],
        vec![muted(format!("{active} / {}", span.len()), p)],
        width,
    ));
    let whole = metric(&total).max(1);
    let bar = width.saturating_sub(44).clamp(4, 20);
    for (name, model) in history.models(ACTIVITY_DAYS) {
        let share = metric(&model).saturating_mul(100) / whole;
        let filled = usize::try_from(share).unwrap_or(100).min(100) * bar / 100;
        rows.push(split(
            vec![
                Span::raw(format!("{:<18} ", cut(&literal(&name), 18))),
                slate("█".repeat(filled), p),
                muted("░".repeat(bar - filled), p),
                Span::raw(format!(" {share:>3}%")),
            ],
            in_out(&model, styles, p),
            width,
        ));
    }
    rows.push(coverage(history, p));
    rows
}

/// Input and output styled so the metric shown leads.
fn io_styles(output: bool, p: Palette) -> (Style, Style) {
    if output {
        (p.normal().fg(p.muted), p.normal().fg(p.slate()))
    } else {
        (p.normal().fg(p.slate()), p.normal().fg(p.muted))
    }
}

fn in_out(calls: &Calls, styles: (Style, Style), p: Palette) -> Vec<Span<'static>> {
    vec![
        Span::styled(format!("{} in", tokens(calls.input())), styles.0),
        muted(" · ", p),
        Span::styled(format!("{} out", tokens(calls.output)), styles.1),
    ]
}

/// Seven rows of 26 week columns; each cell's shade is its share of the
/// busiest day, blank where nothing was recorded.
fn grid(
    span: &[(chrono::NaiveDate, Day)],
    back: u32,
    metric: &dyn Fn(&Calls) -> u64,
    p: Palette,
) -> Vec<Line<'static>> {
    const SHADES: [&str; 5] = ["·", "░", "▒", "▓", "█"];
    let value = |day: &Day| match day {
        Day::Recorded(calls) => Some(metric(calls)),
        Day::Quiet => Some(0),
        Day::NoRecords => None,
    };
    let peak = span
        .iter()
        .filter_map(|(_, day)| value(day))
        .max()
        .unwrap_or(0)
        .max(1);
    let selected = span.len().saturating_sub(1 + back as usize);
    (0..7)
        .map(|row| {
            let mut spans = vec![muted(
                span.get(row)
                    .map_or_else(String::new, |(date, _)| format!("{:<4}", date.format("%a"))),
                p,
            )];
            for (index, (_, day)) in span.iter().enumerate().skip(row).step_by(7) {
                let shade = match value(day) {
                    None => " ",
                    Some(0) => SHADES[0],
                    Some(v) => {
                        SHADES[usize::try_from(v.saturating_mul(3) / peak + 1)
                            .unwrap_or(4)
                            .min(4)]
                    }
                };
                let mut style: Style = p.normal().fg(p.slate());
                if index == selected {
                    style = p.normal().fg(p.accent).add_modifier(Modifier::REVERSED);
                }
                spans.push(Span::styled(shade, style));
            }
            Line::from(spans)
        })
        .collect()
}
