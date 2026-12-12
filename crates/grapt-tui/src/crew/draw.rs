//! The hub's views. Each draws only the rows it shows, so hundreds of helpers
//! cost what one screen of them does.
use super::roster::{Counts, Decision, Key, Member, State};
use super::{Filter, Pane, View, FIT};
use crate::transcript::palette::Palette;
use grapt_client::cells::{cells, cut};
use grapt_client::format::count;
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};
use std::time::Duration;

fn bold(text: impl Into<String>, p: Palette) -> Span<'static> {
    Span::styled(
        text.into(),
        p.normal().fg(p.text).add_modifier(Modifier::BOLD),
    )
}

fn muted(text: impl Into<String>, p: Palette) -> Span<'static> {
    Span::styled(text.into(), p.normal().fg(p.muted))
}

fn slate(text: impl Into<String>, p: Palette) -> Span<'static> {
    Span::styled(text.into(), p.normal().fg(p.slate()))
}

fn colour(state: State, p: Palette) -> Color {
    match state {
        State::Ask | State::Attention | State::Run => p.accent,
        State::Fail => p.bad,
        State::Done => p.good,
        State::Queue | State::Idle | State::Stop => p.muted,
    }
}

fn glyph(state: State, p: Palette) -> Span<'static> {
    Span::styled(
        format!("{} ", state.glyph()),
        p.normal().fg(colour(state, p)),
    )
}

/// Left spans, then right spans flush to `width`; the left is cut first.
fn split(left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let right_w: usize = right.iter().map(|s| cells(&s.content)).sum();
    let room = width.saturating_sub(right_w + 1);
    let mut spans = Vec::new();
    let mut used = 0;
    for span in left {
        let fit = cut(&span.content, room.saturating_sub(used));
        used += cells(&fit);
        spans.push(Span::styled(fit, span.style));
    }
    if right_w > 0 && width > right_w {
        spans.push(Span::raw(" ".repeat(width.saturating_sub(used + right_w))));
        spans.extend(right);
    }
    Line::from(spans)
}

pub(super) fn clock(duration: Duration) -> String {
    match duration.as_secs() {
        n if n >= 3600 => format!("{}h {}m", n / 3600, n / 60 % 60),
        n if n >= 60 => format!("{}m {:02}s", n / 60, n % 60),
        n => format!("{n}s"),
    }
}

fn tokens(member: &Member) -> String {
    let input = member
        .input
        .map_or("input unreported".into(), |n| format!("{} in", count(n)));
    let output = member
        .output
        .map_or("output unreported".into(), |n| format!("{} out", count(n)));
    format!("{input} · {output}")
}

/// One helper as a row: glyph, name, what it does, and its time.
fn row(member: &Member, chosen: bool, width: usize, p: Palette) -> Line<'static> {
    // With nothing pending and no task, where it runs says more than its
    // state, which the right column already shows.
    let mut what = member.pending();
    if what == member.state.label() {
        what.clone_from(&member.host);
    }
    let name = if chosen {
        bold(&member.name, p)
    } else {
        slate(&member.name, p)
    };
    split(
        vec![
            Span::styled(if chosen { "› " } else { "  " }, p.normal().fg(p.accent)),
            glyph(member.state, p),
            name,
            muted(format!("  {what}"), p),
        ],
        vec![muted(
            member
                .elapsed
                .map_or_else(|| member.state.label().to_owned(), clock),
            p,
        )],
        width,
    )
}

fn counts_line(counts: Counts, p: Palette) -> Line<'static> {
    let mut spans = Vec::new();
    for state in State::ALL {
        let n = counts.get(state);
        if n == 0 {
            continue;
        }
        if !spans.is_empty() {
            spans.push(muted(" · ", p));
        }
        spans.push(Span::styled(
            format!("{} {n} {}", state.glyph(), state.label()),
            p.normal().fg(colour(state, p)),
        ));
    }
    if spans.is_empty() {
        spans.push(muted("No helpers in this session or project.", p));
    }
    Line::from(spans)
}

impl Pane {
    pub fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, recipient: &str, p: Palette) {
        frame.render_widget(Clear, area);
        let block = Block::default().borders(Borders::ALL).style(p.normal());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 4 || inner.width < 10 {
            // Too small for the hub, but never hide a pending confirmation.
            let text = self
                .confirm
                .as_ref()
                .map_or("Agents: enlarge the window · Esc back", |confirm| {
                    confirm.prompt.as_str()
                });
            let line = Line::from(muted(cut(text, usize::from(inner.width)), p));
            frame.render_widget(Paragraph::new(line), inner);
            return;
        }
        let width = usize::from(inner.width);
        // Header, then the body, then the notice, recipient and hint lines.
        let body_height = usize::from(inner.height).saturating_sub(5);
        let mut body = match (&self.detail, self.view()) {
            (Some(key), _) => {
                let key = key.clone();
                self.detail_lines(&key, width, p)
            }
            (None, View::Prime) => self.prime_lines(width, p),
            (None, View::Teams) => self.team_lines(width, p),
            (None, View::All) => self.all_lines(width, body_height, p),
            (None, View::Attention) => self.attention_lines(width, p),
        };
        body.truncate(body_height);
        let mut lines = vec![self.header(width, p), Line::default()];
        lines.extend(body);
        while lines.len() < usize::from(inner.height).saturating_sub(3) {
            lines.push(Line::default());
        }
        lines.push(match (&self.confirm, &self.notice) {
            (Some(confirm), _) => Line::from(Span::styled(
                cut(&confirm.prompt, width),
                p.normal().fg(p.accent).add_modifier(Modifier::BOLD),
            )),
            (None, Some(notice)) => Line::from(muted(cut(notice, width), p)),
            (None, None) => Line::default(),
        });
        lines.push(split(
            vec![
                Span::styled("› ", p.normal().fg(p.accent)),
                muted("Messages go to ", p),
                bold(recipient, p),
            ],
            vec![muted("Esc chat", p)],
            width,
        ));
        lines.push(Line::from(muted(cut(self.hint(), width), p)));
        frame.render_widget(Paragraph::new(lines).style(p.normal()), inner);
    }

    fn header(&self, width: usize, p: Palette) -> Line<'static> {
        let mut left = vec![Span::styled(
            "Agents  ",
            p.normal().fg(p.accent).add_modifier(Modifier::BOLD),
        )];
        for view in View::TABS {
            let title = match view {
                View::Prime => "Prime".to_owned(),
                View::Teams => "Teams".to_owned(),
                View::All | View::Attention => format!("All {}", self.roster.members.len()),
            };
            let style = if view == self.view() && self.detail.is_none() {
                p.normal()
                    .fg(p.panel)
                    .bg(p.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                p.normal().fg(p.muted)
            };
            left.push(Span::styled(format!(" {title} "), style));
            left.push(Span::raw(" "));
        }
        let issues = self.roster.issues().len();
        let right = if issues > 0 {
            vec![Span::styled(
                format!("! {issues} need attention"),
                p.normal().fg(p.accent),
            )]
        } else {
            vec![muted("no open issues", p)]
        };
        split(left, right, width)
    }

    fn hint(&self) -> &'static str {
        if self.confirm.is_some() {
            return "y confirm · any other key cancels";
        }
        match (&self.detail, self.view()) {
            (Some(_), _) => "Esc back · p Prime · the controls above act on this helper only",
            (None, View::All) if self.list.searching => "type to search · Enter/↓ done · Esc clear",
            (None, View::All) => "Esc back · ↑↓ PgUp/PgDn select · Enter open · / search · Tab filter · ! attention · x stop",
            (None, View::Teams) => "Esc back · ←→ views · ↑↓ team · Enter open team · ! attention · / find",
            (None, View::Attention) => "Esc back · ↑↓ choose · Enter open · p Prime",
            (None, View::Prime) => "Esc chat · ←→ views · ↑↓ choose · Enter open · ! attention · / find",
        }
    }

    fn prime_lines(&self, width: usize, p: Palette) -> Vec<Line<'static>> {
        let members = &self.roster.members;
        let counts = Counts::of(members);
        let mut lines = vec![split(
            vec![bold(self.roster.lead.clone(), p), muted("'s helpers", p)],
            vec![muted(format!("{} helpers", members.len()), p)],
            width,
        )];
        if members.len() <= FIT {
            lines.extend(
                members
                    .iter()
                    .map(|m| row(m, self.prime.as_ref() == Some(&m.key), width, p)),
            );
        } else {
            let done = counts.get(State::Done);
            let bar = width.saturating_sub(24).clamp(4, 40);
            let filled = done * bar / members.len().max(1);
            lines.push(Line::from(vec![
                Span::styled("█".repeat(filled), p.normal().fg(p.good)),
                muted("░".repeat(bar - filled), p),
                Span::raw(format!(" {done} of {} done", members.len())),
            ]));
            lines.push(counts_line(counts, p));
        }
        let mut finished: Vec<&Member> =
            members.iter().filter(|m| m.state == State::Done).collect();
        finished.sort_by_key(|m| std::cmp::Reverse(m.updated_ms));
        if !finished.is_empty() {
            lines.push(Line::default());
            lines.push(split(
                vec![bold("Latest results", p)],
                vec![muted(format!("{} done", finished.len()), p)],
                width,
            ));
            for member in finished.iter().take(2) {
                lines.push(split(
                    vec![
                        Span::styled("✓ ", p.normal().fg(p.good)),
                        slate(&member.name, p),
                        muted(format!("  {}", member.pending()), p),
                    ],
                    Vec::new(),
                    width,
                ));
            }
        }
        lines.push(Line::default());
        lines.extend(self.issue_preview(width, p));
        if self.burst != super::Burst::default() {
            let super::Burst {
                completed,
                failed,
                started,
            } = self.burst;
            lines.push(Line::from(muted(
                format!(
                    "Since opened: {completed} completed · {started} started · {failed} failed"
                ),
                p,
            )));
        }
        lines
    }

    /// The first few issues, chosen ones marked, with how many there are.
    fn issue_preview(&self, width: usize, p: Palette) -> Vec<Line<'static>> {
        let issues = self.roster.issues();
        if issues.is_empty() {
            return vec![Line::from(vec![
                Span::styled("✓ ", p.normal().fg(p.good)),
                muted("No pending decisions or failures.", p),
            ])];
        }
        let mut lines = vec![split(
            vec![bold("Needs attention", p)],
            vec![muted(format!("! view all {}", issues.len()), p)],
            width,
        )];
        let chosen = if self.roster.members.len() <= FIT {
            None
        } else {
            self.prime.as_ref()
        };
        for member in issues.iter().take(3) {
            lines.push(issue_row(member, chosen == Some(&member.key), width, p));
        }
        lines
    }

    fn team_lines(&self, width: usize, p: Palette) -> Vec<Line<'static>> {
        let teams = self.roster.teams();
        let mut lines = vec![
            Line::from(muted(
                format!(
                    "{} teams by agent definition or seat role · Q waits for a provider slot · Ask waits for you",
                    teams.len()
                ),
                p,
            )),
            split(
                vec![muted("  Team", p)],
                vec![muted(" Done  Run    Q  Ask Fail Stop", p)],
                width,
            ),
        ];
        let chosen = self
            .teams
            .as_ref()
            .and_then(|name| {
                teams
                    .iter()
                    .position(|t| t.name.map(str::to_owned) == *name)
            })
            .unwrap_or(0);
        for (at, team) in teams.iter().enumerate() {
            let c = Counts::of(team.members.iter().copied());
            let cell = |n: usize| {
                if n == 0 {
                    "    ·".to_owned()
                } else {
                    format!("{n:>5}")
                }
            };
            let name = if at == chosen {
                bold(team.title().to_owned(), p)
            } else {
                slate(team.title().to_owned(), p)
            };
            lines.push(split(
                vec![
                    Span::styled(
                        if at == chosen { "› " } else { "  " },
                        p.normal().fg(p.accent),
                    ),
                    name,
                    muted(format!("  {} of {}", c.get(State::Done), c.total()), p),
                ],
                vec![
                    Span::raw(cell(c.get(State::Done))),
                    Span::raw(cell(c.get(State::Run))),
                    muted(cell(c.get(State::Queue)), p),
                    Span::styled(
                        cell(c.get(State::Ask) + c.get(State::Attention)),
                        p.normal().fg(p.accent),
                    ),
                    Span::styled(cell(c.get(State::Fail)), p.normal().fg(p.bad)),
                    muted(cell(c.get(State::Stop)), p),
                ],
                width,
            ));
        }
        if let Some(team) = teams.get(chosen) {
            let (input, all) = team.input();
            let reported = team.members.iter().filter(|m| m.input.is_some()).count();
            lines.push(Line::default());
            lines.push(Line::from(vec![
                slate(team.title().to_owned(), p),
                muted(format!(" · {} helpers", team.members.len()), p),
            ]));
            lines.push(Line::from(muted(
                if reported == 0 {
                    "Team input unreported · output unreported".to_owned()
                } else if all {
                    format!("Team input {} · output unreported", count(input))
                } else {
                    format!(
                        "Team input {} from {reported} of {} helpers · output unreported",
                        count(input),
                        team.members.len()
                    )
                },
                p,
            )));
        }
        lines
    }

    fn all_lines(&mut self, width: usize, height: usize, p: Palette) -> Vec<Line<'static>> {
        let chosen = self.chosen();
        let listed: Vec<Member> = self.listed().into_iter().cloned().collect();
        let mut title = vec![bold(
            match &self.list.team {
                Some(Some(team)) => team.clone(),
                Some(None) => "Ungrouped".to_owned(),
                None => "All helpers".to_owned(),
            },
            p,
        )];
        if self.list.filter != Filter::Everyone {
            title.push(muted(" · ", p));
            title.push(Span::styled(
                self.list.filter.label(),
                p.normal().fg(p.accent),
            ));
        }
        let mut lines = vec![
            split(title, vec![muted("Tab filter", p)], width),
            counts_line(Counts::of(&self.roster.members), p),
        ];
        // Title, counts, search, info and its gap take five rows.
        let page = height.saturating_sub(6).max(1);
        self.list.page = page;
        let at = chosen.unwrap_or(0);
        if at < self.list.top {
            self.list.top = at;
        } else if at >= self.list.top + page {
            self.list.top = at + 1 - page;
        }
        self.list.top = self.list.top.min(listed.len().saturating_sub(page));
        let shown = if listed.is_empty() {
            "0 results".to_owned()
        } else {
            let last = (self.list.top + page).min(listed.len());
            format!("{}–{last} / {}", self.list.top + 1, listed.len())
        };
        let query = if self.list.query.is_empty() && !self.list.searching {
            muted("Name, team, task or host", p)
        } else {
            Span::raw(format!(
                "{}{}",
                self.list.query,
                if self.list.searching { "▏" } else { "" }
            ))
        };
        lines.push(split(
            vec![Span::styled("/ ", p.normal().fg(p.accent)), query],
            vec![muted(shown, p)],
            width,
        ));
        for member in listed.iter().skip(self.list.top).take(page) {
            lines.push(row(
                member,
                chosen.is_some() && listed.get(at).map(|m| &m.key) == Some(&member.key),
                width,
                p,
            ));
        }
        lines.push(Line::default());
        match listed.get(at).filter(|_| chosen.is_some()) {
            Some(member) => lines.push(split(
                vec![
                    slate(&member.name, p),
                    muted(
                        format!(
                            " · {} · {}",
                            member.team.as_deref().unwrap_or("Ungrouped"),
                            member.host
                        ),
                        p,
                    ),
                ],
                vec![muted("Enter open", p)],
                width,
            )),
            None => lines.push(Line::from(muted(
                "No matching helpers · Esc clears the filters",
                p,
            ))),
        }
        lines
    }

    fn attention_lines(&self, width: usize, p: Palette) -> Vec<Line<'static>> {
        let issues = self.roster.issues();
        let mut lines = vec![split(
            vec![bold("Needs attention", p)],
            vec![muted(format!("{} open", issues.len()), p)],
            width,
        )];
        if issues.is_empty() {
            lines.push(Line::from(muted("No pending decisions or failures.", p)));
        }
        let chosen = self
            .attention
            .clone()
            .or_else(|| issues.first().map(|m| m.key.clone()));
        for member in &issues {
            lines.push(issue_row(
                member,
                chosen.as_ref() == Some(&member.key),
                width,
                p,
            ));
        }
        lines
    }

    fn detail_lines(&self, key: &Key, width: usize, p: Palette) -> Vec<Line<'static>> {
        let Some(member) = self.roster.find(key) else {
            return vec![
                Line::from(Span::styled(
                    "This helper is no longer listed.",
                    p.normal().fg(p.bad).add_modifier(Modifier::BOLD),
                )),
                Line::from(muted(
                    "It stopped reporting or was removed. Its decisions are stale, and nothing typed or chosen here will reach another helper.",
                    p,
                )),
            ];
        };
        let mut crumbs = vec![slate(self.roster.lead.clone(), p), muted(" › ", p)];
        if let Some(team) = &member.team {
            crumbs.push(muted(format!("{team} › "), p));
        }
        crumbs.push(bold(&member.name, p));
        let mut lines = vec![
            split(
                crumbs,
                vec![Span::styled(
                    format!("{} {}", member.state.glyph(), member.state.label()),
                    p.normal().fg(colour(member.state, p)),
                )],
                width,
            ),
            split(
                vec![muted(
                    format!(
                        "{} · {}",
                        member.host,
                        member
                            .elapsed
                            .map_or_else(|| "elapsed unreported".into(), clock)
                    ),
                    p,
                )],
                vec![muted(tokens(member), p)],
                width,
            ),
            Line::from(muted(
                format!(
                    "Parent {} · model {}",
                    member
                        .parent
                        .as_deref()
                        .unwrap_or("none (a StateEngine seat)"),
                    member.model.as_deref().unwrap_or("unreported")
                ),
                p,
            )),
            Line::default(),
        ];
        if !member.task.is_empty() {
            lines.push(Line::from(muted(
                format!(
                    "Task from {}",
                    member.parent.as_deref().unwrap_or("its project")
                ),
                p,
            )));
            lines.push(Line::from(Span::raw(cut(&member.task, width))));
            lines.push(Line::default());
        }
        lines.extend(self.callout(member, width, p));
        lines
    }

    /// What the helper waits on, and the controls it supports.
    fn callout(&self, member: &Member, width: usize, p: Palette) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        match (&member.decision, member.state) {
            (
                Some(Decision::Approval {
                    title,
                    subtitle,
                    live,
                    ..
                }),
                _,
            ) => {
                lines.push(Line::from(bold(
                    format!("Approve for {}: {title}", member.name),
                    p,
                )));
                lines.push(Line::from(muted(cut(subtitle, width), p)));
                lines.push(Line::from(muted(
                    if *live {
                        format!(
                            "One request from {} on {} only · a allow once · d deny",
                            member.name, member.host
                        )
                    } else {
                        "This request is no longer pending.".to_owned()
                    },
                    p,
                )));
            }
            (Some(Decision::Question), _) => {
                lines.push(Line::from(bold("It asked a question.", p)));
                lines.push(Line::from(muted(
                    "Enter opens its conversation to answer it there.",
                    p,
                )));
            }
            (None, State::Fail) => {
                lines.push(Line::from(Span::styled(
                    format!("Ended {}", member.status),
                    p.normal().fg(p.bad),
                )));
                lines.push(Line::from(muted(
                    "Enter opens its conversation to see what happened. Retry is not offered for helpers.",
                    p,
                )));
            }
            (None, State::Attention) => {
                lines.push(Line::from(bold(
                    "It needs attention in its own harness.",
                    p,
                )));
                lines.push(Line::from(muted(
                    "Enter opens the seat to read and message it; its approvals are answered there.",
                    p,
                )));
            }
            (None, state) => lines.push(Line::from(muted(
                format!("{} {}", state.glyph(), member.pending()),
                p,
            ))),
        }
        lines.push(Line::default());
        let mut controls = vec![format!(
            "Enter open {}",
            if member.local() {
                "conversation"
            } else {
                "seat"
            }
        )];
        if super::stoppable(member) {
            controls.push("x stop".into());
        }
        let issues = self.roster.issues();
        if let Some(at) = issues.iter().position(|m| m.key == member.key) {
            controls.push(format!("n next issue ({} of {})", at + 1, issues.len()));
        } else if !issues.is_empty() {
            controls.push(format!("n first of {} issues", issues.len()));
        }
        lines.push(Line::from(muted(controls.join(" · "), p)));
        lines
    }
}

fn issue_row(member: &Member, chosen: bool, width: usize, p: Palette) -> Line<'static> {
    split(
        vec![
            Span::styled(if chosen { "› " } else { "  " }, p.normal().fg(p.accent)),
            glyph(member.state, p),
            if chosen {
                bold(&member.name, p)
            } else {
                slate(&member.name, p)
            },
            muted(format!("  {}", member.pending()), p),
        ],
        vec![Span::styled(
            member.host.clone(),
            Style::default().fg(p.muted),
        )],
        width,
    )
}
