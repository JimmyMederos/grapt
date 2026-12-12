use crate::editor::Editor as TextArea;
use crate::ids::Agent;
use crate::transcript::{markdown::literal, palette::Palette, view::Transcript};
use grapt_client::PermissionAsk;
use ratatui::{
    layout::Rect,
    widgets::{Block, Paragraph},
    Frame,
};
use std::collections::VecDeque;

pub struct Ui {
    pub bindings: crate::keybindings::Bindings,
    pub chords: crate::keybindings::Matcher,
    /// The one key-owning overlay open at a time; see [`ActiveModal`].
    pub modal: Option<ActiveModal>,
    pub preferences: crate::settings::Preferences,
    pub connect: crate::connect::Connect,
    pub images: crate::images::Images,
    pub pastes: crate::paste_fold::PasteFold,
    pub views: crate::views::Views,
    pub queued: grapt_client::wire::QueuedInputPreview,
    pub followups: crate::followups::Queue,
    pub sending: crate::sending::Sending,
    pub quit: crate::quit::Quit,
    pub selection: crate::selection::Selection,
    pub clipboard: crate::clipboard::State,
    pub activity: crate::activity::Activity,
    pub transcript: Transcript,
    pub slash: crate::slash::Completion,
    pub recall: crate::recall::Recall,
    pub forms: crate::forms::Board,
    pub launch: crate::launch::Launch,
    pub composer: TextArea<'static>,
    /// Modal state, consulted only while the input mode is Vim.
    pub vim: crate::vim::Vim,
    pub mentions: crate::mentions::Mentions,
    pub agents: Vec<Agent>,
    /// Whether the last session-list read could list anything.
    pub catalog: grapt_client::CatalogReach,
    pub session_pins: crate::sessions::Pins,
    pub switcher: crate::subagents::Switcher,
    pub permission: Option<PermissionAsk>,
    /// Every permission ask the client holds, across helpers.
    pub asks: Vec<PermissionAsk>,
    pub permission_input: grapt_client::permission_input::PermissionInput,
    pub policy: Option<String>,
    pub bypass_permissions: bool,
    pub mail_recovery: crate::mail_status::Recovery,
    pub mail_attention: Option<grapt_api::wire::MailAttentionInfo>,
    /// StateEngine continuity's level; `None` is unknown and shows nothing.
    pub continuity_attention: Option<grapt_api::wire::ContinuityAttentionInfo>,
    /// One neutral, self-clearing line for a live-event gap.
    pub gap_notice: crate::gap_notice::Notice,
    pub history: HistoryStatus,
    /// The connection from the last backend update, for the heartbeat.
    pub link: crate::ids::Link,
    /// The footer's heartbeat, re-read every UI pass from the backend's own
    /// liveness and the connection; empty of any session activity.
    pub heartbeat: String,
    pub status: String,
    /// A shortcut asked the frame loop to hand the draft to `$VISUAL`.
    pub editor_requested: bool,
    /// What to say once a checkpoint's rewind reopens its prompt; any other
    /// settlement drops it.
    pub checkpoint_next: Option<&'static str>,
    pub directory: Option<String>,
    pub git_branch: Option<String>,
    /// StateEngine's projects and the workspace project's seats.
    pub stateengine: crate::backend::stateengine::StateEngineSnapshot,
    /// The StateEngine seat shown in place of the local conversation.
    pub seat_view: Option<crate::subagents::seat_view::SeatView>,
    /// Messages sent to seats whose outcome has not arrived.
    pub seat_outbox: crate::subagents::seat_view::Outbox,
    pub(crate) home_dir: Option<String>,
    pub repository_status: Option<String>,
    pub command_notice: Option<String>,
    /// The notice describes a result in the Session it was shown for, so a
    /// switch retires it; a service warning stays until the user reads it.
    session_notice: bool,
    pub feedback: Option<grapt_client::projection::feedback::Feedback>,
    pub failed_execution: Option<grapt_client::wire::ExecutionWireId>,
    failed_draft: crate::failed_draft::FailedDraft,
    pub usage: grapt_client::view::status::Snapshot,
    /// Usage recorded across sessions, by day and model, once a source for
    /// it is connected; F4 shows that none is rather than guessing.
    pub usage_history: Option<crate::usage::report::UsageHistory>,
    /// Where the usage read for the open F4 hub stands.
    pub usage_read: crate::usage::report::Reading,
    deferred_safety: Option<(String, Vec<String>)>,
    /// Safety details waiting for the screen to free up, oldest first.
    deferred_receipts: VecDeque<DeferredReceipt>,
    /// Arrival stamp of the newest deferred receipt.
    receipt_seq: u64,
    /// The newest confirmed-effect receipt the user has seen; queued
    /// receipts at or below it are stale and never resurface behind it.
    receipts_seen: u64,
    pub title: String,
    pub palette: Palette,
    pub model: Option<grapt_client::wire::ModelRow>,
    pub pending: Option<String>,
    pub prompt_ready: bool,
    live_running: Option<bool>,
    /// The selected Session's running execution as last shown; a stop key
    /// aims at it so a late stop cannot reach the execution after it.
    pub live_execution: Option<grapt_client::wire::ExecutionWireId>,
    pub permission_scroll: usize,
    pub permission_details: bool,
    permission_status: String,
    pub permission_page: usize,
    pub navigation: crate::navigation::Navigation,
    pub activity_area: Rect,
    conversation_area: Rect,
    pub composer_area: Rect,
    pub transcript_area: Rect,
    transcript_viewport: Rect,
    footer_area: Rect,
    pub(crate) scrollbar_area: Rect,
    pub(crate) scrollbar_grab: Option<crate::mouse::Grab>,
}

#[derive(Default)]
pub struct HistoryStatus {
    /// The last published gap, used to age the notice between backend updates.
    pub stream_gap: bool,
    pub browsing: bool,
}

/// How many deferred receipts may wait at once; beyond the bound the oldest
/// is dropped, so a screen that never frees cannot grow the queue unbounded.
const DEFERRED_RECEIPT_BOUND: usize = 8;

struct DeferredReceipt {
    confirmation: Option<ReceiptConfirmation>,
    notice: String,
    rows: Vec<String>,
}

/// A receipt for a confirmed effect in the active session is retired by
/// leaving that session or viewing a newer confirmed effect.
struct ReceiptConfirmation {
    session: Option<grapt_client::wire::SessionWireId>,
    seq: u64,
}

impl Ui {
    /// Show an update's rows as the page moves it carries allow, and settle
    /// the outstanding page request after the frame loop's other updates via
    /// [`Self::settle_navigation`]. Returns whether the screen changed and
    /// whether the rows were obsolete, so their patches are dropped too.
    pub fn transcript_update(
        &mut self,
        (reset, start, rows, reconcile): (bool, usize, Vec<grapt_client::Slice>, bool),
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
        let mut composer = TextArea::default();
        composer.set_max_histories(128);
        // The editor retains logical coordinates; our presenter owns wrapping.
        composer.set_wrap_mode(ratatui_textarea::WrapMode::None);
        Self {
            bindings: Default::default(),
            chords: Default::default(),
            modal: None,
            preferences: Default::default(),
            connect: Default::default(),
            images: Default::default(),
            pastes: Default::default(),
            views: Default::default(),
            queued: grapt_client::wire::QueuedInputPreview::default(),
            followups: Default::default(),
            sending: Default::default(),
            quit: crate::quit::Quit::default(),
            selection: crate::selection::Selection::default(),
            clipboard: crate::clipboard::State::default(),
            activity: crate::activity::Activity::default(),
            transcript: Transcript::new(),
            slash: crate::slash::Completion::default(),
            forms: crate::forms::Board::default(),
            launch: crate::launch::Launch::default(),
            composer,
            vim: Default::default(),
            mentions: crate::mentions::Mentions::default(),
            recall: crate::recall::Recall::default(),
            agents: Vec::new(),
            catalog: grapt_client::CatalogReach::Read,
            session_pins: crate::sessions::Pins::default(),
            switcher: crate::subagents::Switcher::default(),
            permission: None,
            asks: Vec::new(),
            permission_input: Default::default(),
            policy: None,
            bypass_permissions: false,
            mail_attention: None,
            continuity_attention: None,
            mail_recovery: Default::default(),
            gap_notice: Default::default(),
            history: HistoryStatus::default(),
            link: crate::ids::Link::default(),
            heartbeat: String::new(),
            status: "Connecting…".into(),
            editor_requested: false,
            checkpoint_next: None,
            directory: None,
            git_branch: None,
            stateengine: Default::default(),
            seat_view: None,
            seat_outbox: Default::default(),
            home_dir: std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|value| value.to_string_lossy().into_owned())
                .filter(|value| !value.is_empty()),
            repository_status: None,
            command_notice: None,
            session_notice: false,
            feedback: None,
            failed_execution: None,
            failed_draft: crate::recovery::FailedDraft::default(),
            usage: grapt_client::view::status::Snapshot::default(),
            usage_history: None,
            usage_read: Default::default(),
            deferred_safety: None,
            deferred_receipts: VecDeque::new(),
            receipt_seq: 0,
            receipts_seen: 0,
            title: "Grapt".into(),
            palette: Palette::new(light),
            model: None,
            pending: None,
            prompt_ready: false,
            live_running: None,
            live_execution: None,
            permission_scroll: 0,
            permission_details: false,
            permission_status: "Connecting…".into(),
            permission_page: 1,
            navigation: crate::navigation::Navigation::default(),
            activity_area: Rect::default(),
            conversation_area: Rect::default(),
            composer_area: Rect::default(),
            transcript_area: Rect::default(),
            transcript_viewport: Rect::default(),
            footer_area: Rect::default(),
            scrollbar_area: Rect::default(),
            scrollbar_grab: None,
        }
    }

    /// Whether anything above the conversation owns input: a permission ask,
    /// the connect screen, an open modal, a focused question or the recall
    /// search.
    pub fn input_owned(&self) -> bool {
        self.connect.visible()
            || self.permission.is_some()
            || self.modal.is_some()
            || self.forms.focused
            || self.recall.searching()
    }

    pub fn mentions_enabled(&self) -> bool {
        !self.input_owned() && !self.launch.has_intent() && self.pending.is_none()
    }

    pub fn permission_update(&mut self, permission: Option<PermissionAsk>) -> bool {
        if self
            .permission
            .as_ref()
            .map(|ask| (&ask.session_id, &ask.request_id))
            != permission
                .as_ref()
                .map(|ask| (&ask.session_id, &ask.request_id))
        {
            self.permission_input = Default::default();
            self.permission_scroll = 0;
            self.permission_details = false;
            self.permission_status.clone_from(&self.status);
        }
        let changed = self.permission != permission;
        self.permission = permission;
        changed
    }

    pub fn question_band_height(&self, height: u16) -> Option<u16> {
        (self.permission.is_none() && self.forms.input_band())
            .then_some(height.saturating_sub(8).min(18))
    }

    pub fn model_update(
        &mut self,
        model: Option<grapt_client::wire::ModelRow>,
        rows: Option<Vec<grapt_client::wire::ModelRow>>,
        result: Option<bool>,
    ) -> bool {
        let changed = self.model != model || rows.is_some() || result.is_some();
        self.model = model;
        if rows.is_some() && matches!(self.modal, Some(ActiveModal::Agents(_))) {
            self.modal = None;
        }
        if let Some(ActiveModal::Models(picker)) = &mut self.modal {
            if let Some(rows) = rows {
                picker.loaded(rows, self.model.as_ref());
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
        self.pending.take_if(|pending| pending == text);
        self.replace_draft_if_unchanged(text, "")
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
            self.deferred_safety = Some((notice, rows));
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
        if let Some((notice, rows)) = self.deferred_safety.take() {
            // Do not settle or replace the new view's pending human draft.
            if self.screen_owned() {
                self.queue_receipt(notice, rows, None);
            } else {
                self.show_notice_text(notice, rows);
                changed = true;
            }
        }
        changed
    }

    fn show_notice_text(&mut self, notice: String, rows: Vec<String>) {
        self.command_notice = Some(notice);
        self.session_notice = true;
        self.modal = Some(ActiveModal::Command {
            pane: crate::command_pane::Pane::safety(rows),
            mcp: None,
        });
    }

    fn queue_receipt(
        &mut self,
        notice: String,
        rows: Vec<String>,
        confirmation: Option<ReceiptConfirmation>,
    ) {
        if self.deferred_receipts.len() == DEFERRED_RECEIPT_BOUND {
            self.deferred_receipts.pop_front();
        }
        self.deferred_receipts.push_back(DeferredReceipt {
            confirmation,
            notice,
            rows,
        });
    }

    /// Surface the next queued safety detail once nothing owns input.
    pub fn settle_deferred_receipt(&mut self) -> bool {
        let active = self.recall.selected();
        self.deferred_receipts.retain(|receipt| {
            receipt.confirmation.as_ref().is_none_or(|confirmation| {
                confirmation.session.as_ref() == active && confirmation.seq > self.receipts_seen
            })
        });
        if self.input_owned() {
            return false;
        }
        let Some(receipt) = self.deferred_receipts.pop_front() else {
            return false;
        };
        if let Some(confirmation) = receipt.confirmation {
            self.receipts_seen = confirmation.seq;
        }
        self.show_notice_text(receipt.notice, receipt.rows);
        true
    }

    /// A status-only warning, such as a failed read or an integration
    /// notice. It is not tied to the Session shown, so a switch keeps it
    /// visible until the user's next key.
    pub fn service_notice(&mut self, notice: String) {
        self.command_notice = Some(notice);
        self.session_notice = false;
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

    fn screen_owned(&self) -> bool {
        self.user_working()
            || self.connect.visible()
            || self.permission.is_some()
            || self.forms.focused
            || self.recall.searching()
    }

    pub fn command_update(&mut self, mut done: crate::backend::commands::Completion) {
        use crate::backend::commands::View;
        self.pending = None;
        // A checkpoint's follow-up leads the rewind's own notice, which stays
        // shown, where a status line would be replaced by the next update.
        if let Some(next) = self.checkpoint_next.take() {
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
            self.replace_draft_if_unchanged(
                &done.text,
                done.replacement.as_deref().unwrap_or_default(),
            );
        }
        let screen_owned = self.screen_owned();
        let had_view = done.view.is_some();
        match done.view {
            // A status-only notice is a footer line, never a modal: it
            // retires just the panes a result replaces, keeping the palette
            // or settings the user is working in. An error detail, like an
            // MCP 503, stays immediately visible instead of waiting behind
            // an open help pane.
            Some(View::Notice(message)) => {
                if !self.user_working() {
                    self.modal = None;
                }
                self.service_notice(message);
            }
            // Safety details and confirmed effects wait for the screen to
            // free up. Other late views leave the user's overlay alone.
            Some(_) if screen_owned => {
                let confirmed = done.keep_as_safety();
                if let Some(View::NoticeText { notice, rows }) = done.view {
                    let confirmation = confirmed.then(|| {
                        self.receipt_seq += 1;
                        ReceiptConfirmation {
                            session: done.session,
                            seq: self.receipt_seq,
                        }
                    });
                    self.queue_receipt(notice, rows, confirmation);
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
                    &self.agents,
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
        if !screen_owned && had_view && done.effect != crate::backend::commands::Effect::None {
            // The user has seen a newer confirmed effect: every queued
            // receipt at or below it is stale and never resurfaces.
            self.receipts_seen = self.receipt_seq;
        }
    }

    /// A roster refresh opens the picker only when no other modal owns the
    /// slot, and refreshes one already open in place. A delayed or
    /// background roster — startup, a catalog refresh — never displaces a
    /// modal the user opened.
    pub fn roster_update(&mut self, roster: Vec<grapt_client::wire::AgentRow>) -> bool {
        match self.modal {
            None | Some(ActiveModal::Agents(_)) => {
                self.modal = Some(ActiveModal::Agents(crate::agents::Picker::new(roster)));
                true
            }
            Some(_) => false,
        }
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

    pub fn workspace_update(&mut self, directory: Option<&str>) -> bool {
        if self.directory.as_deref() == directory {
            return false;
        }
        self.directory = directory.map(str::to_owned);
        self.git_branch = None;
        true
    }

    pub fn stateengine_update(
        &mut self,
        snapshot: crate::backend::stateengine::StateEngineSnapshot,
    ) -> bool {
        if self.stateengine == snapshot {
            return false;
        }
        self.stateengine = snapshot;
        crate::subagents::seat_view::settle(self);
        true
    }

    pub fn git_branch_update(&mut self, branch: Option<String>) -> bool {
        if self.git_branch == branch {
            return false;
        }
        self.git_branch = branch;
        true
    }

    pub fn session_update(
        &mut self,
        selected: Option<grapt_client::wire::SessionWireId>,
        running: bool,
    ) -> bool {
        let initialized = self.live_running.is_some();
        let activity_changed = self.live_running != Some(running);
        self.live_running = Some(running);
        let changed = self.recall.session(selected.clone(), &mut self.composer);
        if changed {
            // A checkpoint's follow-up hint belongs to the Session it ran in.
            self.checkpoint_next = None;
            self.deferred_receipts.retain(|receipt| {
                receipt
                    .confirmation
                    .as_ref()
                    .is_none_or(|confirmation| confirmation.session == selected)
            });
            self.chords.cancel();
            self.mail_recovery = crate::mail_status::Recovery::default();
            self.activity = crate::activity::Activity::default();
            self.failed_draft = crate::recovery::FailedDraft::default();
            let current_draft = self.composer.lines().join("\n");
            self.pastes.prune(&current_draft);
            crate::mouse::cancel(self);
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
            if std::mem::take(&mut self.session_notice) {
                self.command_notice = None;
            }
            if initialized && matches!(self.modal, Some(ActiveModal::Models(_))) {
                self.modal = None;
            }
        }
        changed || activity_changed
    }

    /// Single choke point expanding folded paste chips into outgoing prompt text.
    /// Refuses orphaned/corrupted chip sentinels so raw tokens never reach the service.
    pub fn outgoing_draft(&self) -> Result<String, &'static str> {
        self.pastes.expand_checked(&draft(self))
    }

    /// Clear or replace the composer when its current (raw or expanded) text still
    /// matches `expected`, pruning any retired paste entries.
    pub fn replace_draft_if_unchanged(&mut self, expected: &str, replacement: &str) -> bool {
        let pastes = &self.pastes;
        let replaced = self.recall.replace_if_matches(
            |raw| raw == expected || pastes.expand_checked(raw).ok().as_deref() == Some(expected),
            replacement,
            &mut self.composer,
        );
        if replaced {
            let remaining = self.composer.lines().join("\n");
            self.pastes.prune(&remaining);
        }
        replaced
    }

    pub fn submission_accepted(&mut self, text: &str) -> bool {
        self.failed_draft.submitted(text);
        self.replace_draft_if_unchanged(text, "")
    }

    pub fn restore_failed_input(&mut self) -> bool {
        if !matches!(
            self.feedback,
            Some(grapt_client::projection::feedback::Feedback::Failed { .. })
        ) || self.pending.is_some()
            || self.running()
            || self.history.browsing
            || self.recall.searching()
            || self.launch.has_intent()
        {
            return false;
        }
        self.failed_draft.restore(
            self.failed_execution.as_ref(),
            self.transcript.latest_prompt(),
            &mut self.composer,
        )
    }

    pub fn policy_banner(&self) -> Option<&str> {
        self.policy.as_deref().and_then(|line| {
            let line = line
                .strip_prefix("Bypass permissions on | ")
                .or_else(|| line.strip_prefix("Bypass permissions on (last confirmed) | "))
                .unwrap_or(line);
            (!line.starts_with("Preset:")).then_some(line)
        })
    }

    /// The Vim mode indicator, while the input mode is Vim.
    pub fn vim_label(&self) -> Option<&'static str> {
        (self.preferences.values.input_mode == crate::settings::InputMode::Vim)
            .then(|| self.vim.label())
    }

    pub fn running(&self) -> bool {
        // Before the first backend snapshot, retain the existing session-row
        // presentation. Afterwards, the selected session may be outside that page.
        self.live_running.unwrap_or_else(|| {
            self.agents
                .iter()
                .any(|agent| agent.current && crate::subagents::running(&agent.status))
        })
    }

    /// What the running turn is waiting on, from facts already installed.
    ///
    /// A provider-slot wait outranks compaction because the slot decision is
    /// what gates progress; both are reported while the turn is still running.
    pub fn activity_phase(&self) -> crate::activity::Phase {
        if matches!(
            self.feedback,
            Some(grapt_client::projection::feedback::Feedback::WaitingForCapacity { .. })
        ) {
            return crate::activity::Phase::WaitingForCapacity;
        }
        if matches!(
            self.feedback,
            Some(grapt_client::projection::feedback::Feedback::WaitingForProviderSlot { .. })
        ) {
            return crate::activity::Phase::WaitingForProvider;
        }
        if self.transcript.compacting() {
            return crate::activity::Phase::Compacting;
        }
        let in_child = self
            .agents
            .iter()
            .any(|agent| agent.current && agent.row.parent.is_some());
        if !in_child {
            let helpers = crate::subagents::running_helpers(&self.agents);
            if helpers > 0 {
                return crate::activity::Phase::WaitingForHelpers(helpers);
            }
        }
        crate::activity::Phase::Thinking
    }

    /// Whether the seat is actively executing (not paused on user input or
    /// startup, and not settled in a failed state).
    pub fn display_running(&self, running: bool) -> bool {
        running
            && self.failed_execution.is_none()
            && self.permission.is_none()
            && !self.forms.input_band()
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
            self.display_running(running),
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

    fn paint_conversation_with_hero(
        &mut self,
        frame: &mut Frame<'_>,
        viewport: Rect,
        retained: bool,
        previous: Option<&ratatui::buffer::Buffer>,
    ) {
        let p = self.palette;
        let hero_lines = crate::hero::lines(self, viewport, p);
        let visible_hero = if !self.transcript.scrolled() && !hero_lines.is_empty() {
            let hero_h = hero_lines.len();
            let cap = usize::from(viewport.height).saturating_add(hero_h);
            let content_h = self.transcript.content_rows_bounded(viewport.width, cap);
            let overflow = (hero_h + content_h).saturating_sub(usize::from(viewport.height));
            hero_h
                .saturating_sub(overflow)
                .min(usize::from(viewport.height))
        } else {
            0
        };
        let hero_rect = Rect {
            height: visible_hero as u16,
            ..viewport
        };
        let body_rect = Rect {
            y: viewport.y.saturating_add(visible_hero as u16),
            height: viewport.height.saturating_sub(visible_hero as u16),
            ..viewport
        };
        self.transcript_area = body_rect;
        if !self.selection.hold(frame.buffer_mut(), body_rect) {
            if visible_hero > 0 {
                let start = hero_lines.len() - visible_hero;
                crate::hero::draw_slice(hero_lines[start..].to_vec(), frame, hero_rect, p);
            }
            if retained {
                self.transcript.paint_changed(frame, body_rect, p, previous);
            } else {
                self.transcript.paint(frame, body_rect, p);
            }
        }
    }

    pub fn draw_stream(
        &mut self,
        frame: &mut Frame<'_>,
        previous: Option<&ratatui::buffer::Buffer>,
    ) {
        self.paint_conversation_with_hero(frame, self.transcript_viewport, true, previous);
        self.transcript
            .draw_scrollbar(frame, self.scrollbar_area, self.palette);
        // The canvas still holds the previous label; a reserved row with no
        // label now is painted blank rather than left showing it.
        let label = self.activity_label();
        crate::composer::status(
            frame,
            self.activity_area,
            label.as_deref().or(self.activity.active().then_some("")),
            self.activity.phase(),
            self.palette,
        );
        self.draw_footer(frame, self.footer_area);
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        let p = self.palette;
        frame.render_widget(Block::default().style(p.normal()), area);
        if self.connect.visible()
            && self.permission.is_none()
            && !self.agents.iter().any(|agent| agent.current)
        {
            self.connect.draw(frame, center_compact(area, 72, 22), p);
            crate::chrome::draw_bypass(
                self,
                frame,
                Rect {
                    y: area
                        .bottom()
                        .saturating_sub(crate::chrome::footer_height(self, area.width)),
                    height: crate::chrome::footer_height(self, area.width).min(area.height),
                    ..area
                },
            );
            return;
        }
        let (composer_rows, cursor_row) =
            crate::forms::editor::rows(&self.composer, area.width.saturating_sub(4), p);
        let recovery = crate::recovery::rows(self, usize::from(crate::chrome::inner(area).width));
        let policy = self.policy_banner();
        let policy_rows = usize::from(policy.is_some());
        let shown_seats = crate::subagents::seats::shown(&self.stateengine);
        let switcher_rows = self
            .switcher
            .height(&self.agents, &shown_seats, area.height);
        let regions = crate::composer::layout(
            area,
            composer_rows.len() + self.images.len(),
            recovery.len() + policy_rows,
            switcher_rows,
            self.activity.active(),
            self.question_band_height(area.height),
            crate::chrome::footer_height(self, area.width),
        );
        if let Some(policy) = policy {
            frame.render_widget(
                Paragraph::new(grapt_client::cells::cut(
                    &literal(policy).replace('\n', " "),
                    usize::from(crate::chrome::inner(area).width),
                ))
                .style(p.normal().fg(if policy.starts_with("BYPASS") {
                    p.bad
                } else {
                    p.accent
                })),
                Rect {
                    y: area.y,
                    height: regions.banner.height.min(1),
                    ..crate::chrome::inner(regions.banner)
                },
            );
        }
        if !recovery.is_empty() {
            frame.render_widget(
                Paragraph::new(recovery.join("\n")).style(
                    p.normal()
                        .fg(
                            if self.command_notice.is_some()
                                && self.feedback.is_none()
                                && matches!(self.status.as_str(), "Connected" | "Connecting…")
                            {
                                p.accent
                            } else {
                                p.bad
                            },
                        )
                        .bg(p.panel),
                ),
                Rect {
                    y: area.y.saturating_add(policy_rows as u16),
                    height: regions.banner.height.saturating_sub(policy_rows as u16),
                    ..crate::chrome::inner(regions.banner)
                },
            );
        }
        let permission_area = self.draw_conversation(frame, regions, (composer_rows, cursor_row));
        self.draw_overlays(frame, area, permission_area);
    }

    fn queued_band_lines(&self, width: usize) -> Vec<String> {
        let mut queued = grapt_client::view::queued_input_lines(&self.queued, width);
        queued.extend(self.sending.lines(width));
        queued.extend(self.followups.lines(width));
        queued
    }

    /// The local transcript, or a viewed StateEngine seat's in its place.
    fn paint_body(&mut self, frame: &mut Frame<'_>, transcript: Rect) {
        if let Some(view) = &mut self.seat_view {
            // The local transcript is hidden: nothing there takes clicks.
            self.transcript_area = Rect::default();
            view.paint(frame, transcript, &self.stateengine, self.palette);
        } else {
            self.paint_conversation_with_hero(frame, transcript, false, None);
        }
    }

    /// The local transcript's scrollbar; a seat view scrolls by keys and wheel.
    fn draw_body_scrollbar(&self, frame: &mut Frame<'_>) {
        if self.seat_view.is_none() {
            self.transcript
                .draw_scrollbar(frame, self.scrollbar_area, self.palette);
        }
    }

    fn carve_helper_header(
        &mut self,
        buf: &mut ratatui::buffer::Buffer,
        mut conversation: Rect,
        viewing_helper: bool,
        active_agent: Option<&str>,
    ) -> Rect {
        let header = if (viewing_helper || self.seat_view.is_some()) && conversation.height >= 2 {
            let bar = Rect {
                height: 1,
                ..conversation
            };
            conversation.y = conversation.y.saturating_add(1);
            conversation.height = conversation.height.saturating_sub(1);
            bar
        } else {
            Rect::default()
        };
        if let Some(view) = &self.seat_view {
            let lead = crate::subagents::lead_name(&self.agents, active_agent);
            self.switcher
                .draw_seat_header(buf, header, view, &lead, self.palette);
        } else {
            self.switcher
                .draw_helper_header(buf, header, &self.agents, active_agent, self.palette);
        }
        conversation
    }

    fn draw_conversation(
        &mut self,
        frame: &mut Frame<'_>,
        regions: crate::composer::Regions,
        composer: (Vec<ratatui::text::Line<'static>>, usize),
    ) -> Option<Rect> {
        let p = self.palette;
        let (composer_rows, cursor_row) = composer;
        let active_agent = crate::chrome::active_agent_name(self);
        let helper_of = crate::subagents::viewing_helper(&self.agents, active_agent.as_deref());
        self.conversation_area = regions.transcript;
        let mut conversation = self.carve_helper_header(
            frame.buffer_mut(),
            regions.transcript,
            helper_of.is_some(),
            active_agent.as_deref(),
        );
        let permission_area = self.permission.as_ref().map(|ask| {
            let width = conversation.width.saturating_sub(4);
            let height = crate::permission::height(
                ask,
                (self.status != "Connected").then_some(self.status.as_str()),
                width,
                self.permission_details,
            )
            .min(conversation.height.saturating_sub(1));
            conversation.height = conversation.height.saturating_sub(height);
            Rect::new(
                conversation.x.saturating_add(2),
                conversation.bottom(),
                width,
                height,
            )
        });
        let queued = self.queued_band_lines(usize::from(conversation.width.saturating_sub(4)));
        let queued_height = (queued.len() as u16).min(conversation.height.saturating_sub(1));
        let transcript = Rect {
            x: conversation.x.saturating_add(2),
            width: conversation.width.saturating_sub(4),
            height: conversation.height.saturating_sub(queued_height),
            ..conversation
        };
        self.transcript_viewport = transcript;
        self.paint_body(frame, transcript);
        frame.render_widget(
            Paragraph::new(queued.join("\n")).style(p.normal().fg(p.muted)),
            Rect {
                y: conversation.bottom().saturating_sub(queued_height),
                height: queued_height,
                ..transcript
            },
        );
        self.scrollbar_area = Rect::new(
            conversation.right().saturating_sub(1),
            conversation.y,
            u16::from(conversation.width > 0),
            transcript.height,
        );
        self.draw_body_scrollbar(frame);
        self.activity_area = regions.activity;
        crate::composer::status(
            frame,
            regions.activity,
            self.activity_label().as_deref(),
            self.activity.phase(),
            p,
        );
        self.switcher.draw_strip(
            frame.buffer_mut(),
            regions.strip,
            &self.agents,
            &crate::subagents::seats::shown(&self.stateengine),
            active_agent.as_deref(),
            p,
        );
        self.composer_area = regions.composer;
        crate::composer::paint(
            frame,
            regions.composer,
            composer_rows,
            cursor_row,
            p,
            crate::composer::Labels {
                mode: self.vim_label(),
                empty: draft(self).is_empty(),
                agent: active_agent.as_deref(),
                helper_of: helper_of.as_ref().map(|(h, l)| (h.as_str(), l.as_str())),
                seat: self
                    .seat_view
                    .as_ref()
                    .map(|view| (view.name.as_str(), view.provider.as_str())),
                has_folded_paste: self.pastes.has_chips(&draft(self)),
                running: self.running(),
                bypass: self.bypass_permissions,
                mentions: self.mentions.inserted(),
            },
            &mut self.images,
        );
        if self.mentions_enabled() && !self.forms.input_band() {
            self.mentions.draw(frame, regions.composer, p);
        }
        self.footer_area = regions.footer;
        self.draw_footer(frame, regions.footer);
        permission_area
    }

    fn draw_overlays(&mut self, frame: &mut Frame<'_>, area: Rect, permission_area: Option<Rect>) {
        let p = self.palette;
        if let Some(ask) = &self.permission {
            if self.permission_status != self.status {
                if self.status != "Connected" {
                    self.permission_scroll = 0;
                }
                self.permission_status.clone_from(&self.status);
            }
            let notice = (self.status != "Connected").then_some(self.status.as_str());
            if let Some(panel) = permission_area {
                self.permission_page = crate::permission::draw(
                    frame,
                    panel,
                    ask,
                    notice,
                    &mut self.permission_scroll,
                    self.permission_details,
                    p,
                );
            }
            return;
        }
        if !self.forms.input_band() {
            self.slash.draw(frame, self.composer_area, p);
        }
        self.draw_active_modal(frame, area);
        // A focused question paints only while no modal takes the screen;
        // a modal open over it hides the form, exactly as the old priority
        // order hid it.
        if self.forms.focused && self.modal.is_none() {
            if self.forms.input_band() {
                self.forms.draw_ask(frame, self.composer_area, p);
            } else {
                self.forms.draw(frame, center(area, 94, 90), p);
            }
        }
        self.connect.draw(frame, center_compact(area, 72, 22), p);
        crate::chrome::draw_bypass(self, frame, self.footer_area);
    }

    fn draw_active_modal(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let p = self.palette;
        // At most one modal is open, so exactly this one paints; the keys
        // routed to it are the keys its variant handles below.
        if let Some(ActiveModal::Palette(picker)) = &self.modal {
            let rows = self.palette_entries(picker.query());
            dim_buffer(frame.buffer_mut(), area);
            if let Some(ActiveModal::Palette(picker)) = &mut self.modal {
                picker.draw(
                    frame,
                    center_compact(area, 76, 22),
                    &rows,
                    &self.bindings,
                    p,
                );
            }
        } else if let Some(ActiveModal::Shortcuts(pane)) = &self.modal {
            let dim_region = Rect {
                height: self
                    .composer_area
                    .y
                    .saturating_sub(self.conversation_area.y),
                ..self.conversation_area
            };
            pane.draw(frame, dim_region, self.composer_area, &self.bindings, p);
        } else if let Some(ActiveModal::Settings(picker)) = &self.modal {
            let mut values = self.preferences.values;
            values.light = self.palette.light;
            picker.draw(frame, center(area, 80, 65), values, p);
        } else if let Some(ActiveModal::Grants(pane)) = &mut self.modal {
            pane.draw(frame, center(area, 94, 90), p);
        } else if matches!(self.modal, Some(ActiveModal::Usage(_))) {
            // The pane reads the whole interface, so it is drawn out of place.
            if let Some(ActiveModal::Usage(mut pane)) = self.modal.take() {
                let context = crate::usage::Context::of(self);
                pane.draw(frame, center(area, 94, 90), &context, p);
                self.modal = Some(ActiveModal::Usage(pane));
            }
        } else if matches!(self.modal, Some(ActiveModal::Crew(_))) {
            // The hub reads the live roster, so it is drawn out of place.
            if let Some(ActiveModal::Crew(mut pane)) = self.modal.take() {
                pane.refresh(crate::crew::roster::Roster::of(self));
                let recipient = crate::crew::recipient(self);
                pane.draw(frame, center(area, 94, 90), &recipient, p);
                self.modal = Some(ActiveModal::Crew(pane));
            }
        } else if let Some(ActiveModal::Command { pane, .. }) = &mut self.modal {
            pane.draw(frame, center(area, 94, 90), p);
        } else if let Some(ActiveModal::Agents(picker)) = &mut self.modal {
            picker.draw(frame, center_compact(area, 66, 18), p);
        } else if let Some(ActiveModal::Checkpoints(picker)) = &mut self.modal {
            picker.draw(frame, center_compact(area, 78, 22), p);
        } else if let Some(ActiveModal::Models(picker)) = &mut self.modal {
            picker.draw(frame, center_compact(area, 76, 22), self.model.as_ref(), p);
        } else if let Some(ActiveModal::Projects(picker)) = &mut self.modal {
            dim_buffer(frame.buffer_mut(), area);
            picker.draw(frame, center_compact(area, 84, 20), &self.stateengine, p);
        } else if let Some(ActiveModal::Sessions(picker)) = &mut self.modal {
            let (agents, pins) = (&self.agents, &self.session_pins);
            picker.draw(
                frame,
                center_compact(area, 72, 20),
                agents,
                pins,
                self.catalog,
                p,
            );
        }
    }

    fn draw_footer(&self, frame: &mut Frame<'_>, area: Rect) {
        crate::chrome::draw_footer(self, frame, area);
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

fn dim_buffer(buf: &mut ratatui::buffer::Buffer, area: Rect) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_style(cell.style().add_modifier(ratatui::style::Modifier::DIM));
            }
        }
    }
}

fn center(area: Rect, width: u16, height: u16) -> Rect {
    let w = area.width.saturating_mul(width) / 100;
    let h = area.height.saturating_mul(height) / 100;
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn center_compact(area: Rect, max_width: u16, max_height: u16) -> Rect {
    let w = max_width
        .min(area.width.saturating_sub(4))
        .max(area.width.min(20));
    let h = max_height
        .min(area.height.saturating_sub(2))
        .max(area.height.min(8));
    Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    }
}

pub(crate) fn draft(ui: &Ui) -> String {
    ui.composer.lines().join("\n")
}

impl Ui {
    /// Why a native action cannot run in the current session, if it cannot.
    pub fn action_unavailable(&self, action: crate::action_spec::Action) -> Option<&'static str> {
        use crate::action_spec::Action;
        match action {
            Action::SessionSlot(slot) if self.session_pins.slot(slot).is_none() => {
                Some("Pin a session to fill this slot")
            }
            Action::Models | Action::Agents | Action::Checkpoints if self.pending.is_some() => {
                Some("Wait for the submitted prompt")
            }
            Action::Checkpoints if self.recall.selected().is_none() => {
                Some("Open a session to choose a checkpoint")
            }
            Action::Models | Action::Agents if !self.launch.readiness.attached() => {
                Some("Wait for session setup")
            }
            Action::Questions if self.forms.count() == 0 => Some("No outstanding questions"),
            _ => None,
        }
    }

    /// The command palette rows this session offers for `query`.
    pub(crate) fn palette_entries(&self, query: &str) -> Vec<crate::command_palette::Entry> {
        let unavailable = |action| self.action_unavailable(action);
        let sources = crate::command_palette::Sources {
            bindings: &self.bindings,
            pins: &self.session_pins,
            has_draft: !draft(self).is_empty() || self.images.len() > 0,
            commands: self.slash.commands(),
            unavailable: &unavailable,
        };
        crate::command_palette::entries(sources, query)
    }

    /// Keep scroll intent until the authoritative history replaces the cached tail.
    pub fn advance_history(&mut self) -> Option<grapt_client::client::HistoryMove> {
        if self.views.loading() {
            return None;
        }
        self.navigation.advance(&mut self.transcript)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::CommandId;
    use grapt_client::client::HistoryMove;

    /// One long entry, laid out and read at bottom offset 37.
    fn history() -> Vec<grapt_client::Slice> {
        vec![grapt_client::Slice {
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
        }]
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
    fn running_tool(title: &str) -> Result<grapt_client::Slice, Box<dyn std::error::Error>> {
        Ok(grapt_client::Slice {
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
        })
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
        ui.feedback = Some(Feedback::WaitingForProviderSlot {
            message: "run breathing".into(),
        });
        assert_eq!(ui.activity_phase(), Phase::WaitingForProvider);

        ui.feedback = None;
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
        ui.failed_execution = Some(failed);
        assert!(!ui.display_running(true));
        assert!(
            ui.activity_label().is_none(),
            "failed execution must not display Thinking"
        );

        ui.failed_execution = None;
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
