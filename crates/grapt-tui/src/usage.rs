//! F4: one tabbed view of the session's status, usage, cache reads, activity
//! and preferences. Everything shown is what this device already records;
//! nothing is fetched from a plan, quota or analytics service.
//! Copyright 2025 OpenAI (licenses/openai-codex/).
//! Modified by Grapt: shared usage rows in a bounded, read-only viewport.
//! The shared status presenter owns words; this pane owns only its viewport.
use crate::transcript::palette::Palette;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use grapt_client::{view::status::Snapshot, wire::MessageWireId};
use ratatui::{
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

pub(crate) mod report;
mod tabs;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Status,
    Usage,
    Cache,
    Stats,
    Config,
}

impl Tab {
    const ALL: [Self; 5] = [
        Self::Status,
        Self::Usage,
        Self::Cache,
        Self::Stats,
        Self::Config,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Status => "Status",
            Self::Usage => "Usage",
            Self::Cache => "Cache",
            Self::Stats => "Stats",
            Self::Config => "Config",
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|tab| *tab == self).unwrap_or(0)
    }

    fn step(self, forward: bool) -> Self {
        let next = if forward {
            (self.index() + 1) % Self::ALL.len()
        } else {
            (self.index() + Self::ALL.len() - 1) % Self::ALL.len()
        };
        Self::ALL[next]
    }
}

/// How many days the Usage chart spans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Range {
    Week,
    Month,
}

impl Range {
    pub(crate) fn days(self) -> u32 {
        match self {
            Self::Week => 7,
            Self::Month => 30,
        }
    }
}

/// Days the Stats activity grid spans: 26 weeks.
pub(crate) const ACTIVITY_DAYS: u32 = 26 * 7;

/// What a key did to the pane.
pub enum Outcome {
    Close,
    Kept,
    /// A key for the Config tab's settings list, which saves preferences.
    Config(KeyEvent),
}

pub struct Pane {
    pub(crate) tab: Tab,
    scroll: usize,
    page: usize,
    /// The reply the Cache tab shows; `None` follows the latest.
    pub(crate) reply: Option<MessageWireId>,
    /// Replies the Cache tab last listed, oldest first, and those that came
    /// right after a compaction, for moving between them.
    listed: Vec<MessageWireId>,
    resumed: Vec<MessageWireId>,
    /// The request the Cache tab last scrolled to, so choosing another
    /// brings it into view while scrolling by page stays the user's.
    scrolled_to: Option<Option<MessageWireId>>,
    pub(crate) range: Range,
    /// Days back from the newest recorded day, shared by Usage and Stats so
    /// a chosen date stays chosen.
    pub(crate) day: u32,
    /// The Stats grid and model shares show output rather than input.
    pub(crate) output: bool,
    pub(crate) config: crate::settings::Picker,
}

impl Default for Pane {
    fn default() -> Self {
        Self::at(Tab::Status)
    }
}

impl Pane {
    pub fn at(tab: Tab) -> Self {
        Self {
            tab,
            scroll: 0,
            page: 1,
            reply: None,
            listed: Vec::new(),
            resumed: Vec::new(),
            scrolled_to: None,
            range: Range::Week,
            day: 0,
            output: false,
            config: crate::settings::Picker::default(),
        }
    }

    /// The Cache tab, on one reply's own request.
    pub fn reply(message: MessageWireId) -> Self {
        Self {
            reply: Some(message),
            ..Self::at(Tab::Cache)
        }
    }

    fn show(&mut self, tab: Tab) {
        self.tab = tab;
        self.scroll = 0;
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::F(4) => return Outcome::Close,
            KeyCode::Esc if self.tab == Tab::Config && !self.config.query.is_empty() => {
                self.config.query.clear();
                self.config.cursor = 0;
            }
            KeyCode::Esc => return Outcome::Close,
            // In Config the arrows change a value, as in /settings; Tab
            // still moves between tabs.
            KeyCode::Left | KeyCode::Right if self.tab == Tab::Config => {
                return Outcome::Config(key)
            }
            KeyCode::Left | KeyCode::BackTab => self.show(self.tab.step(false)),
            KeyCode::Right | KeyCode::Tab => self.show(self.tab.step(true)),
            KeyCode::Char(digit @ '1'..='5') if plain && self.tab != Tab::Config => {
                let index = usize::from(digit as u8 - b'1');
                self.show(Tab::ALL[index]);
            }
            KeyCode::PageDown if self.tab != Tab::Stats => {
                self.scroll = self.scroll.saturating_add(self.page.max(1));
            }
            KeyCode::PageUp if self.tab != Tab::Stats => {
                self.scroll = self.scroll.saturating_sub(self.page.max(1));
            }
            _ if self.tab == Tab::Config => return Outcome::Config(key),
            code => self.tab_key(code, plain),
        }
        Outcome::Kept
    }

    fn tab_key(&mut self, code: KeyCode, plain: bool) {
        match (self.tab, code) {
            (Tab::Status, KeyCode::Char('u')) if plain => self.show(Tab::Usage),
            (Tab::Status | Tab::Usage, KeyCode::Char('c')) if plain => self.show(Tab::Cache),
            (Tab::Status, KeyCode::Down) => self.scroll = self.scroll.saturating_add(1),
            (Tab::Status, KeyCode::Up) => self.scroll = self.scroll.saturating_sub(1),
            (Tab::Status, KeyCode::Home) => self.scroll = 0,
            (Tab::Status, KeyCode::End) => self.scroll = usize::MAX,
            (Tab::Usage, KeyCode::Char('r')) if plain => {
                self.range = match self.range {
                    Range::Week => Range::Month,
                    Range::Month => Range::Week,
                };
                self.day = self.day.min(self.range.days() - 1);
            }
            (Tab::Usage, KeyCode::Up) => self.day = (self.day + 1).min(self.range.days() - 1),
            (Tab::Usage | Tab::Stats, KeyCode::Down) => self.day = self.day.saturating_sub(1),
            (Tab::Stats, KeyCode::Up) => self.day = (self.day + 1).min(ACTIVITY_DAYS - 1),
            (Tab::Stats, KeyCode::PageUp) => self.day = (self.day + 7).min(ACTIVITY_DAYS - 1),
            (Tab::Stats, KeyCode::PageDown) => self.day = self.day.saturating_sub(7),
            (Tab::Stats, KeyCode::Char('i')) if plain => self.output = false,
            (Tab::Stats, KeyCode::Char('o')) if plain => self.output = true,
            (Tab::Cache, KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End) => {
                self.move_reply(code);
            }
            (Tab::Cache, KeyCode::Char(key @ ('c' | 'C'))) if plain => self.jump(key == 'c'),
            _ => {}
        }
    }

    /// The next request after a compaction past the chosen one, or the
    /// previous one before it, wrapping around the loaded history.
    fn jump(&mut self, forward: bool) {
        let at = self.chosen();
        let place = |id: &MessageWireId| self.listed.iter().position(|listed| listed == id);
        let mut marks: Vec<(usize, &MessageWireId)> = self
            .resumed
            .iter()
            .filter_map(|id| place(id).map(|index| (index, id)))
            .collect();
        marks.sort_by_key(|(index, _)| *index);
        let next = if forward {
            marks
                .iter()
                .find(|(index, _)| at.is_none_or(|at| *index > at))
                .or(marks.first())
        } else {
            marks
                .iter()
                .rev()
                .find(|(index, _)| at.is_none_or(|at| *index < at))
                .or(marks.last())
        };
        if let Some((_, id)) = next {
            self.reply = Some((*id).clone());
        }
    }

    /// Where the chosen request is listed: the latest when none is chosen,
    /// and nowhere when the chosen one is no longer loaded.
    fn chosen(&self) -> Option<usize> {
        match &self.reply {
            Some(reply) => self.listed.iter().position(|id| id == reply),
            None => self.listed.len().checked_sub(1),
        }
    }

    fn move_reply(&mut self, code: KeyCode) {
        let Some(last) = self.listed.len().checked_sub(1) else {
            return;
        };
        let at = self
            .reply
            .as_ref()
            .and_then(|reply| self.listed.iter().position(|id| id == reply))
            .unwrap_or(last);
        let next = match code {
            KeyCode::Up => at.saturating_sub(1),
            KeyCode::Down => (at + 1).min(last),
            KeyCode::Home => 0,
            _ => last,
        };
        self.reply = Some(self.listed[next].clone());
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        mut area: Rect,
        context: &Context<'_>,
        p: Palette,
    ) {
        if area.width < 30 || area.height < 7 {
            area = frame.area();
        }
        frame.render_widget(Clear, area);
        let block = Block::default().borders(Borders::ALL).style(p.normal());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 || inner.width < 4 {
            return;
        }
        frame.render_widget(Paragraph::new(self.tabs(p)), Rect { height: 1, ..inner });
        let content = Rect {
            y: inner.y + 2,
            height: inner.height.saturating_sub(3),
            ..inner
        };
        let width = usize::from(content.width);
        let rows = match self.tab {
            Tab::Status => tabs::status(context, width, p),
            Tab::Usage => tabs::usage(self, context, width, p),
            Tab::Cache => {
                let listed = tabs::cache(self, context, width, p);
                self.listed = listed.listed;
                self.resumed = listed.resumed;
                if self.scrolled_to.as_ref() != Some(&self.reply) {
                    self.scrolled_to = Some(self.reply.clone());
                    let height = usize::from(content.height);
                    if listed.rows.len() > height {
                        self.scroll = listed.request_row;
                    }
                }
                listed.rows
            }
            Tab::Stats => tabs::stats(self, context, width, p),
            Tab::Config => tabs::config(&self.config, context.values, width, p),
        };
        let height = usize::from(content.height);
        self.page = height.saturating_sub(1).max(1);
        self.scroll = self.scroll.min(rows.len().saturating_sub(height));
        let shown: Vec<Line<'static>> = rows.into_iter().skip(self.scroll).take(height).collect();
        frame.render_widget(Paragraph::new(shown).style(p.normal()), content);
        frame.render_widget(
            Paragraph::new(self.hint()).style(p.normal().fg(p.muted)),
            Rect {
                y: inner.bottom() - 1,
                height: 1,
                ..inner
            },
        );
    }

    fn tabs(&self, p: Palette) -> Line<'static> {
        let mut spans = vec![Span::styled(
            "grapt  ",
            p.normal().fg(p.accent).add_modifier(Modifier::BOLD),
        )];
        for tab in Tab::ALL {
            let style = if tab == self.tab {
                p.normal()
                    .fg(p.panel)
                    .bg(p.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                p.normal().fg(p.muted)
            };
            spans.push(Span::styled(format!(" {} ", tab.title()), style));
            spans.push(Span::raw(" "));
        }
        Line::from(spans)
    }

    fn hint(&self) -> &'static str {
        match self.tab {
            // The way out leads, so a narrow window keeps it.
            Tab::Status => "Esc/F4 close · ←→ tabs · u usage · c cache",
            Tab::Usage => "Esc/F4 close · ←→ tabs · ↑↓ day · r 7d/30d · c cache",
            Tab::Cache => "Esc/F4 close · ←→ tabs · ↑↓ request · c/C next/previous compaction",
            Tab::Stats => "Esc/F4 close · ←→ tabs · ↑↓ day · PgUp/PgDn week · i/o tokens",
            Tab::Config => "Esc back · Tab tabs · type to search · ↑↓ row · ←→/Enter change",
        }
    }
}

/// What the pane reads from the interface each time it draws.
pub struct Context<'a> {
    pub snapshot: &'a Snapshot,
    pub policy: Option<&'a str>,
    pub replies: Vec<report::Reply<'a>>,
    pub status: Vec<(&'static str, String)>,
    pub values: crate::settings::Values,
    /// Usage across sessions by day and model; `None` until a read answers,
    /// which Usage and Stats say rather than guess.
    pub history: Option<&'a report::UsageHistory>,
    /// Where that read stands.
    pub reading: &'a report::Reading,
}

impl<'a> Context<'a> {
    pub fn of(ui: &'a crate::ui::Ui) -> Self {
        let mut values = ui.preferences.values;
        values.light = ui.palette.light;
        Self {
            snapshot: &ui.usage,
            policy: ui.policy.as_deref(),
            replies: ui
                .transcript
                .replies()
                .into_iter()
                .map(|(after_compaction, footer)| report::Reply {
                    after_compaction,
                    footer,
                })
                .collect(),
            status: tabs::status_rows(ui),
            values,
            history: ui.usage_history.as_ref(),
            reading: &ui.usage_read,
        }
    }
}

/// Ask once for the recorded usage each time the hub opens, and forget the
/// answer's standing once it closes, so the next opening reads afresh. True
/// when what the hub shows changed.
pub(crate) fn request_history(ui: &mut crate::ui::Ui, backend: &crate::backend::Backend) -> bool {
    let open = matches!(ui.modal, Some(crate::ui::ActiveModal::Usage(_)));
    match (&ui.usage_read, open) {
        (report::Reading::Idle, true) => {
            ui.usage_read = match crate::backend::send(backend, crate::backend::Command::UsageDays)
            {
                Ok(()) => report::Reading::Pending,
                Err(error) => report::Reading::Failed(error.to_string()),
            };
            true
        }
        (report::Reading::Read | report::Reading::Failed(_), false) => {
            ui.usage_read = report::Reading::Idle;
            false
        }
        _ => false,
    }
}

/// A usage read settled: its days replace the last ones, and a failure
/// leaves no stale days behind to pass for current ones.
pub(crate) fn read_settled(
    ui: &mut crate::ui::Ui,
    read: Result<report::UsageHistory, report::UsageReadError>,
) {
    match read {
        Ok(history) => {
            ui.usage_history = Some(history);
            ui.usage_read = report::Reading::Read;
        }
        Err(reason) => {
            ui.usage_history = None;
            ui.usage_read = report::Reading::Failed(reason.to_string());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod hub_tests;
