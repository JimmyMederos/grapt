//! The Usage overview tab: daily sparkline and token/cost breakdowns.
use super::{bold, coverage, history, label, muted, pick, share, slate, split, tokens};
use crate::transcript::palette::Palette;
use crate::usage::report::{self, Calls, Day, Totals, UsageHistory};
use crate::usage::{Context, Pane};
use ratatui::text::{Line, Span};

/// One cell per day, scaled to the busiest: `▁`…`█`, or `·` for none.
fn spark(values: &[Option<u64>], selected: usize, p: Palette, cell: usize) -> Vec<Line<'static>> {
    const LEVELS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
    let peak = values.iter().flatten().copied().max().unwrap_or(0).max(1);
    let mut bars = Vec::new();
    let mut marks = Vec::new();
    for (index, value) in values.iter().enumerate() {
        let glyph = match value {
            Some(0) | None => "·".to_owned(),
            Some(v) => LEVELS[usize::try_from(v.saturating_mul(7) / peak)
                .unwrap_or(7)
                .min(7)]
            .repeat(cell.saturating_sub(1).max(1)),
        };
        let style = if index == selected {
            p.normal().fg(p.accent)
        } else {
            p.normal().fg(p.slate())
        };
        bars.push(Span::styled(format!("{glyph:<cell$}"), style));
        marks.push(Span::styled(
            format!("{:<cell$}", if index == selected { "▲" } else { "" }),
            p.normal().fg(p.accent),
        ));
    }
    vec![Line::from(bars), Line::from(marks)]
}

pub(in crate::usage) fn usage(
    pane: &Pane,
    context: &Context<'_>,
    width: usize,
    p: Palette,
) -> Vec<Line<'static>> {
    let range = pane.range.days();
    let mut rows = vec![split(
        vec![bold("Estimated API cost", p), muted(" · this device", p)],
        vec![muted(if range == 7 { "[7d] 30d" } else { "7d [30d]" }, p)],
        width,
    )];
    match history(context, p) {
        Ok(history) => {
            rows.extend(days(history, pane, width, p));
            rows.push(coverage(history, p));
        }
        Err(note) => rows.push(note),
    }
    let totals = report::total(&context.replies);
    rows.push(Line::default());
    rows.push(split(
        vec![
            bold("This session", p),
            muted(format!(" · {} replies", totals.replies), p),
        ],
        vec![bold(totals.cost(), p)],
        width,
    ));
    rows.extend(session_breakdown(&totals, width, p));
    rows.extend(footnotes(p, width));
    rows
}

/// The chart of the chosen range, the chosen day and the range's total.
fn days(history: &UsageHistory, pane: &Pane, width: usize, p: Palette) -> Vec<Line<'static>> {
    let range = pane.range.days();
    let span = history.range(range);
    if span.is_empty() {
        return vec![muted("No usage recorded on this device yet.", p).into()];
    }
    let selected = span.len().saturating_sub(1 + pane.day as usize);
    let values: Vec<Option<u64>> = span
        .iter()
        .map(|(_, day)| match day {
            Day::Recorded(calls) => Some(calls.input() + calls.output),
            Day::Quiet => Some(0),
            Day::NoRecords => None,
        })
        .collect();
    let cell = if range == 7 {
        (width / 7).clamp(2, 6)
    } else {
        2
    };
    let mut rows = spark(&values, selected, p, cell);
    if let Some((date, day)) = span.get(selected) {
        let head = vec![pick(p), bold(label(*date), p)];
        match day {
            Day::Recorded(calls) => {
                rows.push(split(
                    [head, vec![muted(format!(" · {} calls", calls.calls), p)]].concat(),
                    vec![bold(calls.cost(), p)],
                    width,
                ));
                rows.extend(call_breakdown(calls, width, p));
            }
            Day::Quiet => rows.push(split(head, vec![muted("0 calls", p)], width)),
            Day::NoRecords => rows.push(split(head, vec![muted("No records", p)], width)),
        }
    }
    let total = report::sum(&span);
    rows.push(split(
        vec![muted(
            format!("{range}-day total · {} calls", total.calls),
            p,
        )],
        vec![bold(total.cost(), p)],
        width,
    ));
    rows
}

fn count_row(name: Span<'static>, count: u64, width: usize) -> Line<'static> {
    split(
        vec![Span::raw("  "), name],
        vec![Span::raw(format!("{} tokens", tokens(count)))],
        width,
    )
}

/// Cache reads, other input and output over day × model calls.
fn call_breakdown(calls: &Calls, width: usize, p: Palette) -> Vec<Line<'static>> {
    let other = if calls.cache_write > 0 {
        format!(
            "Other input · incl. {} cache writes",
            tokens(calls.cache_write)
        )
    } else {
        "Other input".to_owned()
    };
    let mut rows = vec![
        count_row(slate("Cache reads", p), calls.cache_read, width),
        count_row(
            muted(other, p),
            calls.cache_write + calls.other_input,
            width,
        ),
        count_row(Span::raw("Output"), calls.output, width),
        split(
            vec![
                Span::raw("  "),
                muted(format!("{} total input", tokens(calls.input())), p),
            ],
            vec![slate(share(calls.share()), p)],
            width,
        ),
    ];
    if calls.missing_usage > 0 {
        rows.push(
            muted(
                format!(
                    "  {}/{} calls reported no usage; their tokens are not counted",
                    calls.missing_usage, calls.calls
                ),
                p,
            )
            .into(),
        );
    }
    rows
}

/// Cache reads, other input and output for this session's replies.
fn session_breakdown(totals: &Totals, width: usize, p: Palette) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    if totals.measured > 0 {
        rows.push(count_row(slate("Cache reads", p), totals.read, width));
        rows.push(count_row(
            muted("Other input", p),
            totals.other_input(),
            width,
        ));
    } else {
        rows.push(count_row(muted("Input", p), totals.input, width));
    }
    rows.push(count_row(Span::raw("Output"), totals.output, width));
    rows.push(split(
        vec![
            Span::raw("  "),
            muted(format!("{} total input", tokens(totals.input)), p),
        ],
        vec![slate(share(totals.share()), p)],
        width,
    ));
    if totals.reported < totals.replies {
        rows.push(
            muted(
                format!(
                    "  {}/{} replies reported usage",
                    totals.reported, totals.replies
                ),
                p,
            )
            .into(),
        );
    }
    if totals.inconsistent > 0 {
        rows.push(
            muted(
                format!(
                    "  {} replies reported more cached than total input; left out of the share",
                    totals.inconsistent
                ),
                p,
            )
            .into(),
        );
    }
    rows
}

fn footnotes(p: Palette, width: usize) -> Vec<Line<'static>> {
    [
        "Estimate only · USD · each call priced at Grapt's pinned API-equivalent rates.",
        "Per-category costs and separately priced cache writes are not reported per reply.",
        "This session's total leaves out separate compaction calls and retries.",
    ]
    .into_iter()
    .flat_map(|text| grapt_client::cells::wrap(text, width.max(1)))
    .map(|line| muted(line, p).into())
    .collect()
}
