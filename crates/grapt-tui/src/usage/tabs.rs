//! The rows of each F4 tab, from the context the pane was given.
use super::report::{self, Calls, Day, Reading, Reply, Totals, UsageHistory};
use super::{Context, Pane, ACTIVITY_DAYS};
use crate::transcript::{markdown::literal, palette::Palette, turn_footer::CacheShare};
use grapt_client::{
    cells::{cells, cut},
    wire::{MessageWireId, Spelled},
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

/// A row with `left` at the start and `right` flush against the end.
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

fn tokens(count: u64) -> String {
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

pub(super) fn status_rows(ui: &crate::ui::Ui) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    let title = crate::chrome::title(&ui.title);
    rows.push((
        "Session",
        if title.is_empty() {
            "Untitled".into()
        } else {
            title
        },
    ));
    if let Some(directory) = &ui.directory {
        rows.push(("Directory", directory.clone()));
    }
    rows.push((
        "Branch",
        ui.git_branch.clone().unwrap_or_else(|| "unknown".into()),
    ));
    let helpers = crate::subagents::family(&ui.agents).len().saturating_sub(1);
    let agent = crate::chrome::active_agent_name(ui).unwrap_or_else(|| "unknown".into());
    rows.push((
        "Agent",
        match helpers {
            0 => agent,
            1 => format!("{agent} · 1 helper"),
            n => format!("{agent} · {n} helpers"),
        },
    ));
    match &ui.model {
        Some(model) => {
            rows.push(("Model", crate::models::chip(Some(model), 60)));
            rows.push(("Provider", model.provider_id.spelled().to_owned()));
        }
        None => rows.push(("Model", "not selected".into())),
    }
    rows.push((
        "Approvals",
        crate::chrome::permission_mode_label(ui).unwrap_or_else(|| "not reported".into()),
    ));
    let context = ui
        .agents
        .iter()
        .find(|agent| agent.current)
        .map(|agent| &agent.context);
    rows.push((
        "Context",
        match context.and_then(|c| c.used.zip(c.capacity)) {
            Some((used, capacity)) if capacity > 0 => format!(
                "{} / {} · {}% used",
                tokens(used),
                tokens(capacity),
                used.saturating_mul(100) / capacity
            ),
            _ => "not reported".into(),
        },
    ));
    rows.push((
        "Connection",
        match ui.link {
            crate::ids::Link::Connected => "connected".into(),
            crate::ids::Link::Reconnecting(Some(attempt)) => {
                format!("reconnecting · attempt {attempt}")
            }
            crate::ids::Link::Reconnecting(None) => "reconnecting".into(),
            crate::ids::Link::Offline => "offline".into(),
        },
    ));
    let se = &ui.stateengine;
    rows.push((
        "StateEngine",
        match (&se.active_project, se.available) {
            (Some(project), true) => format!("{} · {} seats", project.name, se.seats.len()),
            (None, true) => "running · this directory is not a project".into(),
            (_, false) => "not running".into(),
        },
    ));
    rows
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

pub(super) fn usage(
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

/// The Cache tab's rows, the replies it listed, the first after a
/// compaction, and the row where the chosen request starts.
pub(super) struct Listed {
    pub rows: Vec<Line<'static>>,
    pub listed: Vec<MessageWireId>,
    pub resumed: Vec<MessageWireId>,
    pub request_row: usize,
}

pub(super) fn cache(pane: &Pane, context: &Context<'_>, width: usize, p: Palette) -> Listed {
    let replies = &context.replies;
    let listed: Vec<MessageWireId> = replies.iter().map(|r| r.footer.message.clone()).collect();
    let resumed: Vec<MessageWireId> = replies
        .iter()
        .filter(|reply| reply.after_compaction)
        .map(|reply| reply.footer.message.clone())
        .collect();
    let totals = report::total(replies);
    let mut rows = vec![
        split(
            vec![bold("Cache reads", p), muted(" · this session", p)],
            vec![slate(share(totals.share()), p)],
            width,
        ),
        split(
            vec![muted(
                format!(
                    "{} of {} input tokens",
                    tokens(totals.read),
                    tokens(totals.measured_input)
                ),
                p,
            )],
            vec![muted(
                format!("{} of {} reported", totals.measured, totals.replies),
                p,
            )],
            width,
        ),
    ];
    let Some(last) = listed.len().checked_sub(1) else {
        rows.push(muted("No replies in the loaded history yet.", p).into());
        return Listed {
            request_row: rows.len(),
            rows,
            listed,
            resumed,
        };
    };
    // A pinned reply that is no longer loaded is said to be gone; a later
    // request's details never stand in under its name.
    let pinned = pane
        .reply
        .as_ref()
        .map(|reply| listed.iter().position(|id| id == reply));
    let at = pinned.flatten().unwrap_or(last);
    let gone = matches!(pinned, Some(None));
    rows.push(Line::default());
    rows.push(split(
        vec![bold("Share by request", p)],
        if !resumed.is_empty() {
            vec![
                Span::styled("◆", p.normal().fg(p.amber())),
                muted(" after compaction · c/C", p),
            ]
        } else {
            Vec::new()
        },
        width,
    ));
    rows.extend(timeline(replies, (!gone).then_some(at), width, p));
    let request_row = rows.len();
    if gone {
        rows.push(Line::default());
        rows.push(
            muted(
                "That reply is no longer loaded. ↑↓ choose a loaded request.",
                p,
            )
            .into(),
        );
    } else {
        rows.extend(request(replies[at], at, last, width, p));
    }
    Listed {
        rows,
        listed,
        resumed,
        request_row,
    }
}

/// One column per reply: its measured share, `◆` after a compaction, and
/// `·` where nothing was measured. Only a measured zero takes the lowest
/// bar; any read at all shows above it. `at` is the chosen reply, if loaded.
fn timeline(
    replies: &[Reply<'_>],
    at: Option<usize>,
    width: usize,
    p: Palette,
) -> Vec<Line<'static>> {
    const LEVELS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
    let room = width.max(1);
    let start = (at.unwrap_or(replies.len().saturating_sub(1)) + 1).saturating_sub(room);
    let mut bars = Vec::new();
    let mut marks = Vec::new();
    for (index, reply) in replies.iter().enumerate().skip(start).take(room) {
        let (glyph, colour) = match CacheShare::of(reply.footer) {
            _ if reply.after_compaction => ("◆", p.amber()),
            CacheShare::Measured { read: 0, .. } => (LEVELS[0], p.slate()),
            CacheShare::Measured { read, input } => (
                LEVELS[usize::try_from(read.saturating_mul(7) / input.max(1))
                    .unwrap_or(7)
                    .clamp(1, 7)],
                p.slate(),
            ),
            CacheShare::NoInput | CacheShare::Unreported | CacheShare::Inconsistent { .. } => {
                ("·", p.muted)
            }
        };
        let chosen = at == Some(index);
        let colour = if chosen { p.accent } else { colour };
        bars.push(Span::styled(glyph, p.normal().fg(colour)));
        marks.push(Span::styled(
            if chosen { "▲" } else { " " },
            p.normal().fg(p.accent),
        ));
    }
    vec![Line::from(bars), Line::from(marks)]
}

fn request(
    reply: Reply<'_>,
    at: usize,
    last: usize,
    width: usize,
    p: Palette,
) -> Vec<Line<'static>> {
    let place = if at == last {
        " · latest"
    } else if reply.after_compaction {
        " · resumed after compaction"
    } else if at == 0 {
        " · first loaded"
    } else {
        ""
    };
    let footer = reply.footer;
    let percent = CacheShare::of(footer).percent().map_or_else(
        || "share not measured".into(),
        |percent| format!("{percent} cached"),
    );
    let mut rows = vec![split(
        vec![
            pick(p),
            bold(format!("Request {}", at + 1), p),
            muted(place, p),
        ],
        vec![slate(percent, p)],
        width,
    )];
    // This reply's own record, pinned to its message.
    for line in crate::transcript::turn_footer::details(footer)
        .into_iter()
        .skip(2)
    {
        rows.extend(
            grapt_client::cells::wrap(&line, width.max(1))
                .into_iter()
                .map(Line::from),
        );
    }
    rows.push(Line::default());
    rows.push(bold("Request body", p).into());
    rows.push(Line::from(match footer.request_change {
        Some(change) => format!(
            "Compared with the previous request: {}.",
            change.description()
        ),
        None => "No local comparison was recorded for this request.".into(),
    }));
    for line in grapt_client::cells::wrap(
        "Grapt's own comparison, separate from the provider's cache reads. A kept prefix alone does not explain a cache miss.",
        width.max(1),
    ) {
        rows.push(muted(line, p).into());
    }
    rows
}

pub(super) fn stats(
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
            Span::raw(literal(&picker.query))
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
    rows.push(Line::default());
    rows.push(slate("Privacy", p).into());
    rows.push(split(
        vec![Span::raw("  Usage history")],
        vec![muted("Local only · read-only", p)],
        width,
    ));
    rows.push(
        muted(
            "  Grapt sends no usage, analytics or diagnostics anywhere.",
            p,
        )
        .into(),
    );
    match &picker.notice {
        Some(crate::settings::Notice::Saved(title)) => {
            rows.push(Span::styled(format!("{title} saved"), p.normal().fg(p.good)).into());
        }
        Some(crate::settings::Notice::Failed(reason)) => {
            rows.push(Span::styled(reason.clone(), p.normal().fg(p.bad)).into());
        }
        None => {}
    }
    rows
}
