use crate::transcript::{markdown::literal, palette::Palette, view::Transcript};
use grapt_client::PermissionAsk;

pub(crate) mod chrome;
mod draw;
pub(crate) mod hero;
mod input;
mod layout;
mod notices;
mod permissions;
pub(crate) mod recovery;
mod session;
pub(crate) mod status;
mod tracked;
pub(crate) mod workspace;
pub use input::Input;
pub(crate) use layout::Grab;
pub use layout::Layout;
pub use notices::Notices;
pub use permissions::Permissions;
pub use session::Session;
pub use tracked::Tracked;
pub use workspace::Workspace;

pub struct Ui {
    pub bindings: crate::keybindings::Bindings,
    pub chords: crate::keybindings::Matcher,
    /// The one key-owning overlay open at a time; see [`ActiveModal`].
    pub modal: Option<ActiveModal>,
    pub preferences: crate::settings::Preferences,
    pub connect: crate::connect::Connect,
    pub views: crate::views::Views,
    pub quit: crate::quit::Quit,
    pub selection: crate::selection::Selection,
    pub clipboard: crate::clipboard::State,
    pub activity: crate::activity::Activity,
    pub transcript: Transcript,
    pub forms: crate::forms::Board,
    pub launch: crate::launch::Launch,
    pub switcher: crate::subagents::Switcher,
    pub status: String,
    /// What F4 reports.
    pub usage: Tracked<crate::usage_report::Usage>,
    pub palette: Palette,
    pub navigation: crate::navigation::Navigation,
    /// Where this window works and the seats working there.
    pub workspace: Tracked<Workspace>,
    /// What the shown Session is and how it is connected.
    pub session: Tracked<Session>,
    /// The ask shown, every ask held, and the policy in force.
    pub permissions: Tracked<Permissions>,
    /// The notice line and the safety receipts waiting behind it.
    pub notices: Tracked<Notices>,
    /// The draft being written and what it has sent.
    pub input: Input,
    /// Where the last frame put each region.
    pub layout: Layout,
}

impl Ui {
    /// Show an update's rows as the page moves it carries allow, and settle
    /// the outstanding page request after the frame loop's other updates via
    /// [`Self::settle_navigation`]. Returns whether the screen changed and
    /// whether the rows were obsolete, so their patches are dropped too.
    pub fn transcript_update(
        &mut self,
        (reset, start, rows, reconcile): (bool, usize, Vec<grapt_client::SharedSlice>, bool),
        moves: &[crate::navigation::Move],
    ) -> (bool, bool) {
        use crate::navigation::Page;
        let page = self.navigation.page(moves);
        if page == Page::Obsolete {
            return (false, true);
        }
        // Rows another command paged in keep the reading position.
        let changed = if reconcile
            || (reset && (page == Page::Foreign || self.navigation.preserves_reading()))
        {
            self.transcript.reconcile(rows)
        } else {
            self.transcript.update(reset, start, rows)
        };
        (changed, false)
    }

    /// Settle the outstanding page request, matched by the command that sent
    /// it. A completed move places the view; one a quit discarded leaves the
    /// scroll and its anchor as they are.
    pub fn settle_navigation(
        &mut self,
        moves: &[crate::navigation::Move],
        dropped: &[crate::ids::CommandId],
    ) -> bool {
        for movement in moves {
            self.navigation.complete(*movement, &mut self.transcript);
        }
        self.navigation.dropped(dropped);
        !moves.is_empty() || !dropped.is_empty()
    }

    pub fn new(light: bool) -> Self {
        Self {
            bindings: Default::default(),
            chords: Default::default(),
            modal: None,
            preferences: Default::default(),
            connect: Default::default(),
            views: Default::default(),
            quit: crate::quit::Quit::default(),
            selection: crate::selection::Selection::default(),
            clipboard: crate::clipboard::State::default(),
            activity: crate::activity::Activity::default(),
            transcript: Transcript::new(),
            forms: crate::forms::Board::default(),
            launch: crate::launch::Launch::default(),
            switcher: crate::subagents::Switcher::default(),
            status: "Connecting…".into(),
            usage: Tracked::default(),
            palette: Palette::new(light),
            navigation: crate::navigation::Navigation::default(),
            workspace: Tracked::default(),
            session: Tracked::default(),
            permissions: Tracked::default(),
            notices: Tracked::default(),
            input: Input::new(),
            layout: Layout::default(),
        }
    }

    /// Whether anything above the conversation owns input: a permission ask,
    /// the connect screen, an open modal, a focused question or the recall
    /// search.
    pub fn input_owned(&self) -> bool {
        self.connect.visible()
            || self.permissions.permission.is_some()
            || self.modal.is_some()
            || self.forms.focused
            || self.input.recall.searching()
    }

    pub fn mentions_enabled(&self) -> bool {
        !self.input_owned() && !self.launch.has_intent() && self.input.pending.is_none()
    }

    pub fn permission_update(&mut self, permission: Option<PermissionAsk>) -> bool {
        let status = &self.status;
        self.permissions
            .update(|permissions| permissions.replace(permission, status))
    }

    /// The rows a question card takes in the composer's place: what it needs,
    /// leaving the conversation at least a third of a short screen.
    pub fn question_band_height(&self, area: ratatui::layout::Rect) -> Option<u16> {
        let limit = area.height.saturating_sub(8).max(area.height / 3 * 2);
        (self.permissions.permission.is_none() && self.forms.input_band())
            .then(|| self.forms.card_height(area.width, limit))
    }

    /// The conversation's newest reply, whichever page of it is shown.
    pub(crate) fn last_reply(&self) -> Option<crate::transcript::view::Reply> {
        let history = &self.session.history;
        if history.browsing {
            crate::transcript::view::Reply::last_in(history.live_reply.iter())
        } else {
            self.transcript.last_reply()
        }
    }

    /// Whether the question card is what the pointer acts on.
    pub(crate) fn question_shown(&self) -> bool {
        self.permissions.permission.is_none()
            && !self.connect.visible()
            && self.modal.is_none()
            && self.forms.input_band()
    }

    pub fn model_update(
        &mut self,
        model: Option<grapt_client::wire::ModelRow>,
        rows: Option<Vec<grapt_client::wire::ModelRow>>,
        result: Option<bool>,
    ) -> bool {
        let changed = self.session.model != model || rows.is_some() || result.is_some();
        self.session.edit().model = model;
        if rows.is_some() && matches!(self.modal, Some(ActiveModal::Agents(_))) {
            self.modal = None;
        }
        if let Some(ActiveModal::Models(picker)) = &mut self.modal {
            if let Some(rows) = rows {
                picker.loaded(rows, self.session.model.as_ref());
            }
            if let Some(accepted) = result {
                if accepted {
                    self.modal = None;
                } else {
                    picker.pending = false;
                }
            }
        }
        changed
    }

    /// Selection fencing must discard stale state, not a prior effect warning.
    pub fn accept_selection_update(
        &mut self,
        ticket: Option<crate::ids::CommandId>,
        commands: &mut [Option<crate::backend::commands::Completion>],
    ) -> bool {
        let current = self.views.accept(ticket);
        for command in commands.iter_mut().filter(|_| !current) {
            if let Some(done) = command.take_if(|done| done.safety_only()) {
                self.defer_safety(done);
            }
        }
        current
    }

    /// A command whose prompt the service accepted, settling for a Session no
    /// longer shown: its unchanged draft is still consumed, as a submission's.
    /// A newer submission or retry keeps its own pending marker.
    pub fn settle_sent_command(&mut self, text: &str) -> bool {
        self.input.pending.take_if(|pending| pending == text);
        self.input.replace_draft_if_unchanged(text, "")
    }

    /// A result for a session no longer shown keeps only a safety notice.
    pub fn defer_safety(&mut self, done: crate::backend::commands::Completion) -> bool {
        if !done.safety_only() {
            return false;
        }
        if let crate::backend::commands::Completion {
            view: Some(crate::backend::commands::View::NoticeText { notice, rows }),
            ..
        } = done
        {
            // At most one bounded safety result, never a queue of commands.
            self.notices.edit().defer_safety(notice, rows);
        }
        false
    }

    /// Called after the accepted update's session state has been installed.
    pub fn publish_command_result(
        &mut self,
        command: Option<crate::backend::commands::Completion>,
    ) -> bool {
        let mut changed = false;
        if let Some(command) = command {
            self.command_update(command);
            changed = true;
        }
        if let Some((notice, rows)) = self.notices.take(Notices::take_safety) {
            // Do not settle or replace the new view's pending human draft.
            if self.screen_owned() {
                self.notices.edit().queue(notice, rows, None);
            } else {
                self.show_notice_text(notice, rows);
                changed = true;
            }
        }
        changed
    }

    fn show_notice_text(&mut self, notice: String, rows: Vec<String>) {
        self.notices.edit().session(notice);
        self.modal = Some(ActiveModal::Command {
            pane: crate::command_pane::Pane::safety(rows),
            mcp: None,
        });
    }

    /// Surface the next queued safety detail once nothing owns input.
    pub fn settle_deferred_receipt(&mut self) -> bool {
        let active = self.input.recall.selected().cloned();
        self.notices.update(|notices| {
            notices.retire_stale(active.as_ref());
            false
        });
        if self.input_owned() {
            return false;
        }
        let Some((notice, rows)) = self.notices.take(Notices::next_receipt) else {
            return false;
        };
        self.show_notice_text(notice, rows);
        true
    }

    /// Whether the open modal is one the user is working in — the palette
    /// search, the settings picker, or a Sessions picker holding a typed
    /// filter, rename, or pending change. A late backend result never
    /// displaces it; the panes a result opens replace one another instead.
    fn user_working(&self) -> bool {
        match &self.modal {
            Some(
                ActiveModal::Palette(_) | ActiveModal::Settings(_) | ActiveModal::Shortcuts(_),
            ) => true,
            Some(ActiveModal::Sessions(picker)) => picker.editing() || !picker.query().is_empty(),
            Some(
                ActiveModal::Grants(_)
                | ActiveModal::Usage(_)
                | ActiveModal::Command { .. }
                | ActiveModal::Agents(_)
                | ActiveModal::Models(_),
            )
            | None => false,
            // A typed filter is the user's own work.
            Some(ActiveModal::Projects(picker)) => picker.filtering(),
            // Its choice changes the conversation, so nothing displaces it.
            Some(ActiveModal::Checkpoints(_)) => true,
            // A choice in progress names one helper; nothing displaces it.
            Some(ActiveModal::Crew(_)) => true,
        }
    }

    /// Whether the open modal is a picker the user opened to choose from.
    /// A view the user asks for next replaces it, but a notice — a footer
    /// line or a detail pane no one asked to open over it — never does.
    fn choosing(&self) -> bool {
        match &self.modal {
            Some(
                ActiveModal::Sessions(_)
                | ActiveModal::Models(_)
                | ActiveModal::Agents(_)
                | ActiveModal::Grants(_),
            ) => true,
            Some(
                ActiveModal::Palette(_)
                | ActiveModal::Settings(_)
                | ActiveModal::Shortcuts(_)
                | ActiveModal::Usage(_)
                | ActiveModal::Crew(_)
                | ActiveModal::Command { .. }
                | ActiveModal::Checkpoints(_)
                | ActiveModal::Projects(_),
            )
            | None => false,
        }
    }

    fn screen_owned(&self) -> bool {
        self.user_working()
            || self.connect.visible()
            || self.permissions.permission.is_some()
            || self.forms.focused
            || self.input.recall.searching()
    }

    pub fn command_update(&mut self, mut done: crate::backend::commands::Completion) {
        use crate::backend::commands::View;
        self.input.pending = None;
        // A checkpoint's follow-up leads the rewind's own notice, which stays
        // shown, where a status line would be replaced by the next update.
        if let Some(next) = self.session.edit().checkpoint_next.take() {
            if done.effect == crate::backend::commands::Effect::Reopened {
                done.notice = format!("{next} Edit the reopened prompt and send it when ready.");
                if matches!(done.view, Some(View::Notice(_))) {
                    done.view = Some(View::Notice(done.notice.clone()));
                }
            }
        }
        if done.consume || done.replacement.is_some() {
            // The user may have edited while the protocol worker was busy.
            // Reuse submission's exact-draft check before clearing or expanding.
            self.input.replace_draft_if_unchanged(
                &done.text,
                done.replacement.as_deref().unwrap_or_default(),
            );
        }
        let screen_owned = self.screen_owned();
        // A detail pane also waits behind a picker the user is choosing in.
        let defer =
            screen_owned || (self.choosing() && matches!(done.view, Some(View::NoticeText { .. })));
        let had_view = done.view.is_some();
        match done.view {
            // A status-only notice is a footer line, never a modal: it
            // retires just the panes a result replaces, keeping the palette
            // or settings the user is working in. An error detail, like an
            // MCP 503, stays immediately visible instead of waiting behind
            // an open help pane.
            Some(View::Notice(message)) => {
                if !self.user_working() && !self.choosing() {
                    self.modal = None;
                }
                self.notices.edit().service(message);
            }
            // Safety details and confirmed effects wait for the screen to
            // free up. Other late views leave the user's overlay alone.
            Some(_) if defer => {
                let confirmed = done.keep_as_safety();
                if let Some(View::NoticeText { notice, rows }) = done.view {
                    let confirmed = confirmed.then_some(done.session);
                    self.notices.edit().queue(notice, rows, confirmed);
                }
            }
            Some(View::NoticeText { notice, rows }) => {
                self.show_notice_text(notice, rows);
            }
            Some(View::Grants(snapshot)) => {
                self.modal = Some(ActiveModal::Grants(crate::grants::Pane::new(snapshot)))
            }
            Some(View::Status) => {
                self.modal = Some(ActiveModal::Usage(crate::usage::Pane::default()))
            }
            Some(View::Models) => {
                self.modal = Some(ActiveModal::Models(crate::models::Picker::default()))
            }
            Some(View::Sessions) => {
                self.modal = Some(ActiveModal::Sessions(crate::sessions::Picker::new(
                    &self.session.agents,
                )))
            }
            Some(View::Mcp { rows, verbose }) => {
                self.modal = Some(ActiveModal::Command {
                    pane: crate::command_pane::Pane::new(rows),
                    mcp: Some(verbose),
                });
            }
            Some(View::Text(rows)) => {
                self.modal = Some(ActiveModal::Command {
                    pane: crate::command_pane::Pane::new(rows),
                    mcp: None,
                })
            }
            None => {}
        }
        if !defer && had_view && done.effect != crate::backend::commands::Effect::None {
            // The user has seen a newer confirmed effect: every queued
            // receipt at or below it is stale and never resurfaces.
            self.notices.edit().seen_all();
        }
    }

    /// A roster refresh opens the picker only when nothing owns input, and
    /// refreshes one already open in place. A delayed or background roster
    /// — startup, a catalog refresh — never displaces a modal the user
    /// opened, nor a permission ask, the connect screen, a focused question
    /// or the recall search.
    pub fn roster_update(&mut self, roster: Vec<grapt_client::wire::AgentRow>) -> bool {
        match self.modal {
            Some(ActiveModal::Agents(_)) => {}
            None if !self.input_owned() => {}
            None | Some(_) => return false,
        }
        self.modal = Some(ActiveModal::Agents(crate::agents::Picker::new(roster)));
        true
    }

    pub fn mcp_update(&mut self, summary: Vec<String>, detail: Vec<String>) -> bool {
        let Some(ActiveModal::Command {
            pane,
            mcp: Some(verbose),
        }) = &mut self.modal
        else {
            return false;
        };
        pane.replace(if *verbose { detail } else { summary })
    }

    pub fn stateengine_update(
        &mut self,
        snapshot: crate::backend::stateengine::StateEngineSnapshot,
    ) -> bool {
        if self.workspace.stateengine == snapshot {
            return false;
        }
        self.workspace.edit().stateengine = snapshot;
        workspace::settle_seat_sends(self);
        true
    }

    pub fn session_update(
        &mut self,
        selected: Option<grapt_client::wire::SessionWireId>,
        running: bool,
    ) -> bool {
        let mut observed = (true, false);
        self.session.update(|session| {
            observed = session.observe_running(running);
            observed.1
        });
        let (initialized, activity_changed) = observed;
        let changed = self
            .input
            .recall
            .session(selected.clone(), &mut self.input.composer);
        if changed {
            // A checkpoint's follow-up hint belongs to the Session it ran in.
            self.session.edit().checkpoint_next = None;
            self.notices.edit().leave_session(selected.as_ref());
            self.chords.cancel();
            self.workspace.edit().mail_recovery = crate::mail_status::Recovery::default();
            self.activity = crate::activity::Activity::default();
            self.input.leave_session();
            self.cancel_mouse();
            self.selection.clear();
            self.clipboard.reset();
            if matches!(
                self.modal,
                Some(
                    ActiveModal::Agents(_)
                        | ActiveModal::Command { .. }
                        | ActiveModal::Grants(_)
                        | ActiveModal::Checkpoints(_)
                        | ActiveModal::Shortcuts(_)
                )
            ) {
                self.modal = None;
            }
            self.navigation.reset();
            if initialized && matches!(self.modal, Some(ActiveModal::Models(_))) {
                self.modal = None;
            }
        }
        changed || activity_changed
    }

    pub fn restore_failed_input(&mut self) -> bool {
        if !matches!(
            self.session.feedback,
            Some(grapt_client::projection::feedback::Feedback::Failed { .. })
        ) || self.input.pending.is_some()
            || self.running()
            || self.session.history.browsing
            || self.input.recall.searching()
            || self.launch.has_intent()
        {
            return false;
        }
        self.input.failed_draft.restore(
            self.session.failed_execution.as_ref(),
            self.transcript.latest_prompt(),
            &mut self.input.composer,
        )
    }

    /// The Vim mode indicator, while the input mode is Vim.
    pub fn vim_label(&self) -> Option<&'static str> {
        (self.preferences.values.input_mode == crate::settings::InputMode::Vim)
            .then(|| self.input.vim.label())
    }

    pub fn running(&self) -> bool {
        self.session.running()
    }

    /// What the running turn is waiting on, from facts already installed.
    pub fn activity_phase(&self) -> crate::activity::Phase {
        self.session.phase(self.transcript.compacting())
    }

    /// Whether the seat is actively executing (not paused on user input or
    /// startup, and not settled in a failed state).
    pub fn display_running(&self, running: bool) -> bool {
        running
            && self.session.failed_execution.is_none()
            && self.permissions.permission.is_none()
            && !self.forms.holds_turn()
            && self.launch.readiness != crate::launch::Readiness::Paused
    }

    /// Install the update's form state before observing activity, so clearing
    /// an assistant question restores `Thinking` on the first resumed update.
    pub fn apply_forms_and_activity(
        &mut self,
        selected: Option<grapt_client::wire::SessionWireId>,
        form_location: Option<grapt_client::wire::FormLocation>,
        forms: Vec<grapt_client::wire::FormRow>,
        running: bool,
        streamed_tokens: Option<usize>,
        now: tokio::time::Instant,
    ) -> bool {
        let mut dirty = self.forms.update(selected, form_location, forms);
        dirty |= self.activity.observe(
            self.display_running(running || self.session.waits_for_command),
            streamed_tokens,
            self.activity_phase(),
            now,
        );
        dirty
    }

    pub fn activity_label(&self) -> Option<String> {
        if !self.display_running(true) {
            return None;
        }
        let mut label = self.activity.label()?;
        // Name the running tool and how long THAT tool has run, so the row says
        // what the seat is doing and the number beside it is not the turn's.
        //
        // Only newlines are neutralised: a tool title commonly carries a file
        // name, and rewriting its underscores would rename what the user sees.
        if !matches!(
            self.activity_phase(),
            crate::activity::Phase::WaitingForHelpers(_)
        ) {
            if let Some((tool, elapsed)) = self.transcript.running_tool_elapsed() {
                label.push_str(" · ");
                label.push_str(&literal(tool).replace('\n', " "));
                label.push_str(&format!(" ({})", short_elapsed(elapsed)));
            }
        }
        Some(label)
    }
}

/// A short, bounded duration for a single row: seconds, then minutes, then
/// hours. Tool waits are usually seconds, and the longer forms stay short
/// enough for the footer at narrow widths.
fn short_elapsed(elapsed: std::time::Duration) -> String {
    let seconds = elapsed.as_secs();
    match seconds {
        n if n >= 3600 => format!("{}h {}m", n / 3600, n / 60 % 60),
        n if n >= 60 => format!("{}m {}s", n / 60, n % 60),
        n => format!("{n}s"),
    }
}

/// The one key-owning overlay open at a time, carrying its own state. A
/// single [`Ui::modal`] slot makes two overlapping modals impossible by
/// construction: opening a modal replaces any earlier one, and only the
/// open variant paints or takes keys.
pub enum ActiveModal {
    Palette(crate::command_palette::Picker),
    Shortcuts(crate::shortcuts::Pane),
    Settings(crate::settings::Picker),
    Grants(crate::grants::Pane),
    Usage(crate::usage::Pane),
    /// The Agents hub over local helpers and StateEngine seats.
    Crew(Box<crate::crew::Pane>),
    Command {
        pane: crate::command_pane::Pane,
        /// `Some(verbose)` marks the rows as following MCP updates.
        mcp: Option<bool>,
    },
    Agents(crate::agents::Picker),
    /// Earlier prompts of the selected Session, to rewind or undo to.
    Checkpoints(crate::checkpoints::Picker),
    Models(crate::models::Picker),
    Sessions(crate::sessions::Picker),
    /// StateEngine's registered projects, to open a session in one.
    Projects(crate::projects::Picker),
}

impl ActiveModal {
    /// The nearest session-search debounce deadline, if this is that picker.
    pub(crate) fn search_wait(&self, now: std::time::Duration) -> Option<std::time::Duration> {
        match self {
            Self::Sessions(picker) => picker.search_wait(now),
            Self::Palette(_)
            | Self::Shortcuts(_)
            | Self::Settings(_)
            | Self::Grants(_)
            | Self::Usage(_)
            | Self::Crew(_)
            | Self::Command { .. }
            | Self::Agents(_)
            | Self::Checkpoints(_)
            | Self::Models(_)
            | Self::Projects(_) => None,
        }
    }
}

pub(crate) fn draft(ui: &Ui) -> String {
    ui.input.draft()
}

impl Ui {
    /// Why a native action cannot run in the current session, if it cannot.
    pub fn action_unavailable(&self, action: crate::action_spec::Action) -> Option<&'static str> {
        use crate::action_spec::Action;
        match action {
            Action::SessionSlot(slot) if self.session.session_pins.slot(slot).is_none() => {
                Some("Pin a session to fill this slot")
            }
            Action::Models | Action::Agents | Action::Checkpoints
                if self.input.pending.is_some() =>
            {
                Some("Wait for the submitted prompt")
            }
            Action::Checkpoints if self.input.recall.selected().is_none() => {
                Some("Open a session to choose a checkpoint")
            }
            Action::Models | Action::Agents if !self.launch.readiness.attached() => {
                Some("Wait for session setup")
            }
            Action::Questions if self.forms.count() == 0 => Some("No outstanding questions"),
            Action::CopyReply if self.last_reply().is_none() => Some("No response to copy yet"),
            _ => None,
        }
    }

    /// The command palette rows this session offers for `query`.
    pub(crate) fn palette_entries(&self, query: &str) -> Vec<crate::command_palette::Entry> {
        let unavailable = |action| self.action_unavailable(action);
        let sources = crate::command_palette::Sources {
            bindings: &self.bindings,
            pins: &self.session.session_pins,
            has_draft: !draft(self).is_empty() || self.input.images.len() > 0,
            commands: self.input.slash.commands(),
            unavailable: &unavailable,
        };
        crate::command_palette::entries(sources, query)
    }

    /// Keep scroll intent until the authoritative history replaces the cached tail.
    pub fn advance_history(&mut self) -> Option<grapt_client::client::HistoryMove> {
        if self.views.loading() {
            return None;
        }
        let fit = self.hero_fit(self.layout.transcript_viewport).1;
        self.navigation.stay = self.selection.reaching();
        self.navigation.advance(&mut self.transcript, fit)
    }

    /// The hero's rows at `viewport` and how they fit with the transcript.
    pub(crate) fn hero_fit(
        &mut self,
        viewport: ratatui::layout::Rect,
    ) -> (
        Vec<ratatui::text::Line<'static>>,
        crate::navigation::hero::Fit,
    ) {
        let lines = crate::ui::hero::lines(self, viewport, self.palette);
        // From the tail the hero shows only once the transcript, scrolled
        // by `scroll`, no longer fills the viewport: count that far.
        let scroll = if self.transcript.from_top {
            0
        } else {
            self.transcript.scroll
        };
        let cap = usize::from(viewport.height)
            .saturating_add(lines.len())
            .saturating_add(scroll);
        let fit = crate::navigation::hero::Fit {
            hero: lines.len(),
            content: self.transcript.content_rows_bounded(viewport.width, cap),
            viewport: usize::from(viewport.height),
            start: !self.navigation.edges.0,
        };
        (lines, fit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::CommandId;
    use grapt_client::client::HistoryMove;

    /// One long entry, laid out and read at bottom offset 37.
    fn history() -> Vec<grapt_client::SharedSlice> {
        vec![grapt_client::SharedSlice::from(grapt_client::Slice {
            compaction: None,
            kind: grapt_client::projection::SliceKind::User,
            tool_id: None,
            tool_phase: None,
            tool_summary: None,
            ordinal: 0,
            text: (0..120).map(|i| format!("PAGE_{i:03}\n")).collect(),
            read_detail_start: None,
            marks: Vec::new(),
            closed: true,
            footer: None,
            truncated_bytes: 0,
        })]
    }

    /// A UI at bottom offset 37 and a source of command ids.
    fn reading_at_37() -> (Ui, crate::backend::Handoff) {
        let mut ui = Ui::new(false);
        ui.transcript.update(true, 0, history());
        ui.transcript.scroll = 37;
        ui.transcript.visible(40, 10, Palette::new(false));
        (ui, crate::backend::Handoff::default())
    }

    fn sent(ui: &mut Ui, handoff: &crate::backend::Handoff, movement: HistoryMove) -> CommandId {
        ui.navigation.jump(movement);
        let id = handoff
            .envelope(crate::backend::Command::Browse(movement))
            .0;
        ui.navigation.sent(id);
        id
    }

    /// An update carrying a fresh page, applied as the frame loop applies it.
    fn paged(ui: &mut Ui, moves: &[crate::navigation::Move], dropped: &[CommandId]) {
        ui.transcript_update((true, 0, history(), false), moves);
        ui.settle_navigation(moves, dropped);
    }

    #[test]
    fn a_page_request_a_quit_discarded_leaves_the_view_where_it_was() {
        let (mut ui, handoff) = reading_at_37();
        let home = sent(&mut ui, &handoff, HistoryMove::Beginning);
        assert!(ui.settle_navigation(&[], &[home]));
        assert!(!ui.navigation.loading());
        assert_eq!((ui.transcript.from_top, ui.transcript.scroll), (false, 37));
    }

    #[test]
    fn an_older_same_direction_move_never_settles_the_discarded_one() {
        let (mut ui, handoff) = reading_at_37();
        // Ctrl+Home ran; a second Ctrl+Home was discarded by a refused quit.
        let first = sent(&mut ui, &handoff, HistoryMove::Beginning);
        let second = sent(&mut ui, &handoff, HistoryMove::Beginning);
        paged(&mut ui, &[(first, HistoryMove::Beginning, true)], &[second]);
        assert!(!ui.navigation.loading());
        assert_eq!((ui.transcript.from_top, ui.transcript.scroll), (false, 37));
    }

    #[test]
    fn a_late_discard_never_clears_a_fresh_request() {
        let (mut ui, handoff) = reading_at_37();
        let discarded = sent(&mut ui, &handoff, HistoryMove::Beginning);
        // After the refused quit, Ctrl+End asks again before the discard lands.
        let fresh = sent(&mut ui, &handoff, HistoryMove::Latest);
        assert!(ui.settle_navigation(&[], &[discarded]));
        assert!(ui.navigation.loading(), "the fresh request was cleared");
        paged(&mut ui, &[(fresh, HistoryMove::Latest, true)], &[]);
        assert!(!ui.navigation.loading());
    }

    use crate::activity::Phase;
    use grapt_client::projection::feedback::Feedback;

    /// A running tool slice the transcript can present, without a live session.
    fn running_tool(title: &str) -> Result<grapt_client::SharedSlice, Box<dyn std::error::Error>> {
        Ok(grapt_client::SharedSlice::from(grapt_client::Slice {
            compaction: None,
            footer: None,
            kind: grapt_client::projection::SliceKind::Tool,
            tool_id: None,
            tool_phase: Some(grapt_client::projection::ToolPhase::Running),
            tool_summary: Some(grapt_client::projection::ToolSummary {
                terminal_session: None,
                stdin: None,
                title: title.into(),
                duration_ms: None,
                preview: Vec::new(),
                omitted_lines: 0,
                error: None,
                name: "shell".into(),
                argument: "se --help".into(),
                result: String::new(),
            }),
            ordinal: 0,
            text: "tool shell\n".into(),
            read_detail_start: None,
            marks: Vec::new(),
            closed: false,
            truncated_bytes: 0,
        }))
    }

    #[test]
    fn each_phase_has_its_own_label_and_provider_slot_outranks_compaction() {
        let mut ui = Ui::new(false);
        ui.status = "Connected".into();
        assert_eq!(ui.activity_phase(), Phase::Thinking);

        ui.transcript.observe_compacting(true);
        assert_eq!(ui.activity_phase(), Phase::Compacting);

        // A queued provider slot gates progress even while a compaction is
        // recorded, so it wins the label.
        ui.session.edit().feedback = Some(Feedback::WaitingForProviderSlot {
            message: "run breathing".into(),
        });
        assert_eq!(ui.activity_phase(), Phase::WaitingForProvider);

        ui.session.edit().feedback = None;
        ui.transcript.observe_compacting(false);
        assert_eq!(ui.activity_phase(), Phase::Thinking);
    }

    #[test]
    fn activity_label_names_the_running_tool_and_drops_it_when_the_tool_completes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let now = tokio::time::Instant::now();
        let mut ui = Ui::new(false);
        ui.activity.observe(true, None, Phase::Thinking, now);
        ui.transcript.observe_running(true);
        ui.transcript
            .update(true, 0, vec![running_tool("Run bounded command")?]);
        let running = ui.activity_label().ok_or("running label")?;
        assert!(
            running.contains("Run bounded command"),
            "the row names the work: {running}"
        );

        let mut done = running_tool("Run bounded command")?;
        done.tool_phase = Some(grapt_client::projection::ToolPhase::Completed);
        done.closed = true;
        ui.transcript.update(false, 0, vec![done]);
        let finished = ui.activity_label().ok_or("finished label")?;
        assert!(
            !finished.contains("Run bounded command"),
            "a completed tool must leave the row: {finished}"
        );
        Ok(())
    }

    #[test]
    fn paused_and_failed_sessions_never_display_thinking() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = tokio::time::Instant::now();
        let mut ui = Ui::new(false);
        ui.activity.observe(true, None, Phase::Thinking, now);
        assert!(ui.activity_label().is_some());

        ui.launch.readiness = crate::launch::Readiness::Paused;
        assert!(!ui.display_running(true));
        assert!(
            ui.activity_label().is_none(),
            "paused readiness must not display Thinking"
        );

        ui.launch.readiness = crate::launch::Readiness::Ready;
        let failed: grapt_client::wire::ExecutionWireId = serde_json::from_str("\"exec-failed\"")?;
        ui.session.edit().failed_execution = Some(failed);
        assert!(!ui.display_running(true));
        assert!(
            ui.activity_label().is_none(),
            "failed execution must not display Thinking"
        );

        ui.session.edit().failed_execution = None;
        assert!(ui.display_running(true));
        assert!(ui.activity_label().is_some());
        Ok(())
    }

    #[test]
    fn clearing_a_question_form_restores_thinking_on_the_first_resumed_update(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let now = tokio::time::Instant::now();
        let mut ui = Ui::new(false);
        let session = grapt_client::wire::session_id("ses_resume")?;
        let ask_form = grapt_client::wire::FormRow {
            metadata: [("kind".into(), serde_json::json!("request_user_input"))].into(),
            id: grapt_client::wire::form_id("frm_resume")?,
            owner: grapt_client::wire::FormOwner::Session(session.clone()),
            title: "Clarify".into(),
            fields: vec![grapt_client::wire::FormField {
                attributes: Default::default(),
                key: "answer".into(),
                kind: "string".into(),
                title: None,
                required: true,
            }],
        };

        // While the assistant question occupies the input band, Thinking stays hidden.
        ui.apply_forms_and_activity(Some(session.clone()), None, vec![ask_form], true, None, now);
        assert!(ui.forms.input_band());
        assert!(ui.activity_label().is_none());

        // Clearing forms through the real update helper restores Thinking on the
        // very first resumed update.
        ui.apply_forms_and_activity(Some(session), None, Vec::new(), true, None, now);
        assert!(!ui.forms.input_band());
        assert!(
            ui.activity_label().is_some(),
            "first resumed update after clearing question form must display Thinking"
        );
        Ok(())
    }
}
