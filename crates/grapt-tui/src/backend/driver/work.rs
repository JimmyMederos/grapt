//! Active session work (submissions, follow-ups, imports, stops, shells) and
//! command-lane / shutdown coordination.
use crate::backend::{
    command_lane, first_prompt, followups, import, interrupt, ledger::Ledger, user_shell, Command,
    CommandId, Handoff, QuitReply,
};
use crate::bridge::Bridge;
use grapt_client::{wire::SessionWireId, Client, ClientError};
use std::sync::mpsc::{Receiver, SyncSender};

/// Active per-session operations running alongside the command lane.
#[derive(Default)]
pub(super) struct SessionWork {
    pub(super) submissions: first_prompt::Submissions,
    pub(super) followups: followups::Submissions,
    pub(super) imports: import::Import,
    pub(super) stops: interrupt::Stops,
    /// The `!command` waiting for its command to end, off the lane.
    pub(super) shells: user_shell::Shells,
}

impl SessionWork {
    pub(super) fn reconcile_followups(&mut self, client: &Client<Bridge>) -> bool {
        self.followups.reconcile(client)
    }

    pub(super) fn collect_into(
        &mut self,
        ledger: &mut Ledger,
        model_result: &mut Option<(CommandId, bool)>,
    ) {
        ledger.collect(&mut self.submissions, &mut self.followups, model_result);
    }

    /// Advance off-lane stop and shell workers, waking the loop or UI when
    /// either settles.
    pub(super) fn advance_async(
        &mut self,
        wake: &SyncSender<()>,
        ui_wake: &SyncSender<()>,
    ) -> Option<String> {
        let mut notice = None;
        if let Some(stop_notice) = self.stops.advance() {
            notice = Some(stop_notice);
            let _ = ui_wake.try_send(());
            let _ = wake.try_send(());
        }
        if let Some(shell_notice) = self.shells.advance() {
            notice = Some(shell_notice);
            let _ = ui_wake.try_send(());
        }
        notice
    }

    /// Whether a waiting submission may advance on this tick.
    pub(super) fn can_advance_submission(
        &self,
        lane_submitting: bool,
        selected: Option<&SessionWireId>,
    ) -> bool {
        !lane_submitting && (!self.submissions.preparing() || !self.stops.pending_for(selected))
    }

    /// Advance any active import, waking the loop if a command outcome is ready.
    pub(super) fn advance_imports(&mut self, wake: &SyncSender<()>) -> Option<String> {
        let notice = self.imports.advance(&mut self.submissions);
        if self.imports.busy() && self.submissions.command.is_some() {
            let _ = wake.try_send(());
        }
        notice
    }

    pub(super) fn running_in(&self, selected: Option<&SessionWireId>) -> bool {
        self.shells.running_in(selected)
    }

    /// Why a `!command` cannot start now, before its draft is consumed. One
    /// runs at a time, in whichever Session started it.
    pub(super) fn shell_refusal(&self, selected: Option<&SessionWireId>) -> Option<ClientError> {
        let running = self.shells.session()?;
        Some(ClientError::InvalidInput(if Some(running) == selected {
            "Another !command is running here; wait for it, or press Esc to stop it. Draft kept."
        } else {
            "A !command is running in another session; wait for it, or switch there to stop it. Draft kept."
        }))
    }

    pub(super) fn submission_refusal(&self, selected: Option<&SessionWireId>) -> ClientError {
        if self.stops.pending_for(selected) {
            interrupt::submission_refused()
        } else {
            ClientError::SelectionIncomplete
        }
    }
}

/// Command lane, batch intake fencing, and deferred quit-reply coordination.
#[derive(Default)]
pub(super) struct CommandDispatch {
    pub(super) lane: command_lane::Lane,
    backlog: bool,
    /// Commands of the batch now running not yet handled.
    batch_left: usize,
    /// Quits that arrived while a prompt was being sent, answered once it
    /// settles, so the close sees what the prompt started.
    closing: Vec<QuitReply>,
    /// The Session a prompt was accepted in, or may have been, while those
    /// quits waited: the close stops it rather than trust a view not yet
    /// pumped or a selection that has since moved.
    close_started: Option<SessionWireId>,
}

impl CommandDispatch {
    pub(super) fn has_ready_work(&self) -> bool {
        self.backlog || self.lane.ready()
    }

    pub(super) fn fill(&mut self, commands: &Receiver<(CommandId, Command)>, updates: &Handoff) {
        self.backlog = self.lane.fill(commands, updates);
    }

    pub(super) fn set_batch_left(&mut self, left: usize) {
        self.batch_left = left;
    }

    pub(super) fn fenced(&self, updates: &Handoff) -> bool {
        self.batch_left > 0 || updates.intake() > 0 || updates.quit_waiting()
    }

    pub(super) fn is_closing(&self) -> bool {
        !self.closing.is_empty()
    }

    pub(super) fn can_start_startup(&self, updates: &Handoff) -> bool {
        !self.lane.busy() && self.closing.is_empty() && !updates.quit_waiting()
    }

    /// A prompt that settled while quits waited may have started work in
    /// `started`, which the close then stops.
    pub(super) fn note_started(&mut self, started: Option<SessionWireId>) {
        if !self.closing.is_empty() && started.is_some() {
            self.close_started = started;
        }
    }

    pub(super) fn defer_close(&mut self, reply: QuitReply) {
        self.closing.push(reply);
    }

    pub(super) fn take_ready_closes(&mut self) -> Option<(Option<SessionWireId>, Vec<QuitReply>)> {
        if self.lane.submitting() {
            return None;
        }
        let replies = std::mem::take(&mut self.closing);
        let started = std::mem::take(&mut self.close_started);
        Some((started, replies))
    }
}
