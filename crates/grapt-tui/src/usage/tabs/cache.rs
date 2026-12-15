//! The Cache tab: per-reply cache-read timeline and selected request details.
use super::{bold, muted, pick, share, slate, split, tokens};
use crate::transcript::{palette::Palette, turn_footer::CacheShare};
use crate::usage::report::{self, Reply};
use crate::usage::{Context, Pane};
use grapt_client::wire::MessageWireId;
use ratatui::text::{Line, Span};

/// The Cache tab's rows, the replies it listed, the first after a
/// compaction, and the row where the chosen request starts.
pub(in crate::usage) struct Listed {
    pub rows: Vec<Line<'static>>,
    pub listed: Vec<MessageWireId>,
    pub resumed: Vec<MessageWireId>,
    pub request_row: usize,
}

pub(in crate::usage) fn cache(
    pane: &Pane,
    context: &Context<'_>,
    width: usize,
    p: Palette,
) -> Listed {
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
