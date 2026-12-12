//! The checkpoint chooser: the selected Session's earlier prompts, newest
//! first, and what returning to one changes. A choice runs the existing
//! `/rewind <n>` and `/undo` commands; nothing changes until a choice is
//! confirmed, and Esc always leaves without one. A rewind is bound to the
//! prompt its row showed: if the service counts a different prompt at that
//! position, nothing is cut.
use crate::transcript::{markdown::literal, palette::Palette};
use crossterm::event::KeyCode;
use grapt_client::client::ShownPrompt;
use ratatui::{
    layout::{Alignment, Rect},
    style::Modifier,
    text::Line,
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
    Frame,
};

/// `/rewind` reaches at most this many prompts back; the service also
/// refuses a position beyond its bounded history scan, cutting nothing.
pub const MAX_CHECKPOINTS: usize = 200;
/// The characters of a prompt a row shows.
const EXCERPT_CHARS: usize = 120;

/// One earlier prompt: `/rewind <prompts>` reopens it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub prompts: u64,
    pub excerpt: String,
    /// The prompt as loaded, which its rewind must select.
    pub shown: ShownPrompt,
}

/// A chooser rewind: the typed command and the prompt its row showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewind {
    pub text: String,
    pub shown: ShownPrompt,
}

/// What returning to a checkpoint changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Reopen the prompt; files stay as they are.
    Conversation,
    /// Review the file undo of the latest edited turn.
    Files,
    /// Rewind now, then review the file undo.
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    List,
    Choose,
    Confirm(Choice),
}

/// What a key asks of the interface.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Stay,
    Close,
    /// Close and run `command`; `next` says what to do after it. A rewind
    /// carries the prompt its row showed.
    Run {
        command: String,
        shown: Option<ShownPrompt>,
        next: Option<&'static str>,
    },
}

pub struct Picker {
    rows: Vec<Checkpoint>,
    selected: usize,
    stage: Stage,
    page: usize,
}

impl Picker {
    /// Rows for `prompts`, newest first, as `/rewind` counts them; each is
    /// its loaded text and whether that text is the whole prompt.
    pub fn new<'a>(prompts: impl Iterator<Item = (&'a str, bool)>) -> Self {
        let rows = prompts
            .take(MAX_CHECKPOINTS)
            .zip(1u64..)
            .map(|((text, whole), prompts)| Checkpoint {
                prompts,
                excerpt: excerpt(text),
                shown: ShownPrompt {
                    text: text.to_owned(),
                    whole,
                },
            })
            .collect();
        Self {
            rows,
            selected: 0,
            stage: Stage::List,
            page: 1,
        }
    }

    pub fn key(&mut self, key: KeyCode) -> Outcome {
        let Some(row) = self.rows.get(self.selected) else {
            return match key {
                KeyCode::Esc | KeyCode::Enter => Outcome::Close,
                _ => Outcome::Stay,
            };
        };
        let (prompts, shown) = (row.prompts, row.shown.clone());
        match self.stage {
            Stage::List => {
                let last = self.rows.len().saturating_sub(1);
                self.selected = match key {
                    KeyCode::Esc => return Outcome::Close,
                    KeyCode::Enter => {
                        self.stage = Stage::Choose;
                        return Outcome::Stay;
                    }
                    KeyCode::Up => self.selected.saturating_sub(1),
                    KeyCode::Down => self.selected.saturating_add(1).min(last),
                    KeyCode::PageUp => self.selected.saturating_sub(self.page),
                    KeyCode::PageDown => self.selected.saturating_add(self.page).min(last),
                    KeyCode::Home => 0,
                    KeyCode::End => last,
                    _ => self.selected,
                };
                Outcome::Stay
            }
            Stage::Choose => {
                match key {
                    KeyCode::Esc => self.stage = Stage::List,
                    KeyCode::Char('r') => self.stage = Stage::Confirm(Choice::Conversation),
                    KeyCode::Char('b') => self.stage = Stage::Confirm(Choice::Both),
                    // A file undo review is read-only; its apply is a
                    // separate, explicit `/undo apply`.
                    KeyCode::Char('f') => return run(Choice::Files, prompts, shown),
                    _ => {}
                }
                Outcome::Stay
            }
            Stage::Confirm(choice) => {
                match key {
                    KeyCode::Enter | KeyCode::Char('y') => return run(choice, prompts, shown),
                    KeyCode::Esc | KeyCode::Char('n') => self.stage = Stage::Choose,
                    _ => {}
                }
                Outcome::Stay
            }
        }
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, palette: Palette) {
        frame.render_widget(Clear, area);
        let title = match self.stage {
            Stage::List => " Rewind to ",
            Stage::Choose => " Return to checkpoint · r f b ",
            Stage::Confirm(_) => " Confirm · Enter yes ",
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(palette.normal().bg(palette.panel).fg(palette.faint()))
            .title(Line::styled(
                title,
                palette
                    .normal()
                    .bg(palette.panel)
                    .fg(palette.text)
                    .add_modifier(Modifier::BOLD),
            ))
            .title(
                Line::styled(
                    " esc close ",
                    palette.normal().bg(palette.panel).fg(palette.muted),
                )
                .alignment(Alignment::Right),
            )
            .style(palette.normal().bg(palette.panel));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let Some(row) = self.rows.get(self.selected) else {
            frame.render_widget(
                Paragraph::new("No earlier prompts in this Session's loaded history. Esc closes.")
                    .wrap(Wrap { trim: false }),
                inner,
            );
            return;
        };
        match self.stage {
            Stage::List => {
                self.page = usize::from(inner.height).max(1);
                let rows = self.rows.iter().map(|row| {
                    ListItem::new(Line::from(format!("#{:<3} {}", row.prompts, row.excerpt)))
                });
                frame.render_stateful_widget(
                    List::new(rows)
                        .style(palette.normal().bg(palette.panel).fg(palette.muted))
                        .highlight_symbol("› ")
                        .highlight_style(palette.normal().fg(palette.text).bg(palette.selection())),
                    inner,
                    &mut ListState::default().with_selected(Some(self.selected)),
                );
            }
            Stage::Choose => {
                let lines = choices(row);
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            }
            Stage::Confirm(choice) => {
                let text = confirmation(row, choice);
                frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), inner);
            }
        }
    }
}

fn run(choice: Choice, prompts: u64, shown: ShownPrompt) -> Outcome {
    match choice {
        Choice::Conversation => Outcome::Run {
            command: format!("/rewind {prompts}"),
            shown: Some(shown),
            next: None,
        },
        Choice::Files => Outcome::Run {
            command: "/undo".into(),
            shown: None,
            next: None,
        },
        Choice::Both => Outcome::Run {
            command: format!("/rewind {prompts}"),
            shown: Some(shown),
            next: Some("Conversation rewound. Run /undo to review the latest edited turn's files, then /undo apply to restore them."),
        },
    }
}

/// How many prompts, with their replies, a rewind to `row` removes.
fn removed(row: &Checkpoint) -> String {
    match row.prompts {
        1 => "this prompt and its reply".into(),
        count => format!(
            "this prompt and the {} after it, with their replies",
            count - 1
        ),
    }
}

fn choices(row: &Checkpoint) -> Vec<Line<'static>> {
    vec![
        Line::from(format!("Prompt #{}: {}", row.prompts, row.excerpt)),
        Line::from(""),
        Line::from(format!(
            "r  Rewind conversation only: reopens this prompt for editing and removes {}. Files stay unchanged.",
            removed(row)
        )),
        Line::from(
            "f  Review file undo: previews the latest edited turn's file changes. Nothing changes until /undo apply.",
        ),
        Line::from(
            "b  Rewind, then undo files: rewinds as r does; /undo then reviews the latest edited turn's files.",
        ),
        Line::from(""),
        Line::from("File undo always targets the latest turn that edited files, whichever prompt you choose."),
        Line::from("Esc returns to the list."),
    ]
}

fn confirmation(row: &Checkpoint, choice: Choice) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(format!(
            "Rewind the conversation to before prompt #{}? This removes {}; the prompt reopens in the composer.",
            row.prompts,
            removed(row)
        )),
        Line::from("Files stay unchanged."),
    ];
    if choice == Choice::Both {
        lines.push(Line::from(
            "Afterwards, run /undo to review the file changes and /undo apply to restore them.",
        ));
    }
    lines.push(Line::from(""));
    lines.push(Line::from("Enter or y rewinds · Esc or n goes back."));
    lines
}

/// The first line of `text`, bounded, as a row shows it.
fn excerpt(text: &str) -> String {
    let line = literal(
        text.lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or(""),
    );
    let mut shown: String = line.chars().take(EXCERPT_CHARS).collect();
    if line.chars().count() > EXCERPT_CHARS || text.lines().nth(1).is_some() {
        shown.push('…');
    }
    shown
}

#[cfg(test)]
mod tests;
