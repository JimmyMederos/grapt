//! Bidirectional stdio JSONL mode (`grapt run --bidi-stdio`).

use std::io::Write;
use std::time::Duration;

use grapt_types::SessionId;
use tokio::sync::mpsc;

use super::jsonl::JsonlMessages;
use super::permission_stall::pending_permission_stall;
use super::{
    PermissionWatch, ProgressBound, RunError, RunRows, Runner, MAX_TERMINAL_POLLS,
    TERMINAL_POLL_INTERVAL,
};
use crate::{AdvisoryEvent, ApiClientError, AutoReply, BoundedOutput, OutputError};

mod commands;
mod protocol;

use protocol::{
    emit_error, emit_terminal_error, spawn_stdin_reader, PermissionDecision, ReadyFrame,
    StdinCommand, StdinFrame, TurnCompleteFrame, TurnStatus, MAX_LINE_BYTES, PROTOCOL,
};
#[cfg(test)]
use protocol::{parse_stdin_command, read_bounded_line};

const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(200);

struct ActiveTurn {
    admitted_message_id: String,
    interrupt_requested: bool,
    /// The last interrupt got no answer, so it is asked again.
    interrupt_unanswered: bool,
    queued_reason: Option<String>,
    last_progress_at: tokio::time::Instant,
}

struct BidiSession<'a, O, E> {
    runner: &'a Runner,
    session: &'a SessionId,
    messages: JsonlMessages,
    last_messages: Option<Vec<u8>>,
    permissions: PermissionWatch,
    reconnects: ProgressBound,
    active_turn: Option<ActiveTurn>,
    closing: bool,
    stdin_closed: bool,
    output: &'a mut BoundedOutput<O, E>,
}

pub(super) async fn run_selected<O: Write, E: Write>(
    runner: &Runner,
    session: SessionId,
    output: &mut BoundedOutput<O, E>,
) -> Result<(), RunError> {
    let events = prepare_session(runner, &session, output).await?;
    let rx = spawn_stdin_reader(MAX_LINE_BYTES)?;
    run_prepared(runner, session, events, rx, output).await
}

#[cfg(test)]
async fn run_with_frames<O: Write, E: Write>(
    runner: &Runner,
    session: SessionId,
    rx: mpsc::Receiver<StdinFrame>,
    output: &mut BoundedOutput<O, E>,
) -> Result<(), RunError> {
    let events = prepare_session(runner, &session, output).await?;
    run_prepared(runner, session, events, rx, output).await
}

async fn prepare_session<O: Write, E: Write>(
    runner: &Runner,
    session: &SessionId,
    output: &mut BoundedOutput<O, E>,
) -> Result<crate::client::AdvisoryStream, RunError> {
    output.set_flush_each_write(true);
    runner.configure_session(session).await?;
    let events = subscribe_events(runner, session).await?;
    output.machine(&ReadyFrame {
        r#type: "ready",
        protocol: PROTOCOL,
        session_id: session,
    })?;
    Ok(events)
}

async fn run_prepared<O: Write, E: Write>(
    runner: &Runner,
    session: SessionId,
    events: crate::client::AdvisoryStream,
    rx: mpsc::Receiver<StdinFrame>,
    output: &mut BoundedOutput<O, E>,
) -> Result<(), RunError> {
    let mut state = BidiSession {
        runner,
        session: &session,
        messages: JsonlMessages::default(),
        last_messages: None,
        permissions: PermissionWatch::default(),
        reconnects: ProgressBound::default(),
        active_turn: None,
        closing: false,
        stdin_closed: false,
        output,
    };
    let result = state.run_loop(events, rx).await;
    if let Err(ref error) = result {
        if state.active_turn.is_some() {
            let _ = runner.client.interrupt(&session).await;
        }
        if !matches!(
            error,
            RunError::Output(OutputError::BrokenPipe | OutputError::Io(_))
        ) {
            emit_terminal_error(state.output, error);
        }
    }
    // As for one prompt: the turns ended, but not all their work was done.
    match state.permissions.refused.take() {
        Some(refused) if result.is_ok() => Err(RunError::PermissionRefused(refused)),
        _ => result,
    }
}

impl<O: Write, E: Write> BidiSession<'_, O, E> {
    fn is_done(&self) -> bool {
        self.closing && self.active_turn.is_none()
    }

    async fn run_loop(
        &mut self,
        mut events: crate::client::AdvisoryStream,
        mut rx: mpsc::Receiver<StdinFrame>,
    ) -> Result<(), RunError> {
        self.seed_initial_state().await?;
        let poll = tokio::time::sleep(TERMINAL_POLL_INTERVAL);
        tokio::pin!(poll);
        loop {
            tokio::select! {
                frame = rx.recv(), if !self.stdin_closed => {
                    let was_inactive = self.active_turn.is_none();
                    self.handle_stdin_event(frame).await?;
                    if was_inactive && self.active_turn.is_some() {
                        poll.as_mut().reset(tokio::time::Instant::now() + ACTIVE_POLL_INTERVAL);
                    }
                    if self.is_done() {
                        return Ok(());
                    }
                }
                event = events.next() => {
                    self.handle_advisory(event, &mut events).await?;
                    if self.is_done() {
                        return Ok(());
                    }
                }
                () = &mut poll => {
                    let asked = tokio::time::Instant::now();
                    let changed = self.sync_durable(false).await?;
                    if self.active_turn.is_some() {
                        self.reconnects.observe(changed);
                        self.maybe_interrupt_blocked_close().await?;
                        self.settle_if_inactive(None).await?;
                        self.excuse_reads(asked);
                        if let Some(turn) = self.active_turn.as_ref() {
                            if turn.last_progress_at.elapsed()
                                >= TERMINAL_POLL_INTERVAL
                                    .saturating_mul(MAX_TERMINAL_POLLS)
                            {
                                return Err(RunError::TerminalTimeout {
                                    maximum: MAX_TERMINAL_POLLS,
                                    pending: pending_permission_stall(
                                        &self.permissions.last,
                                        self.session,
                                    ),
                                });
                            }
                        }
                    } else {
                        // Match resident.rs: idle polls reset consecutive stream failures so
                        // routine idle stream renewals succeed without tripping MAX_SSE_RECONNECTS.
                        self.reconnects.observe(true);
                    }
                    if self.is_done() {
                        return Ok(());
                    }
                    let next = if self.active_turn.is_some() {
                        ACTIVE_POLL_INTERVAL
                    } else {
                        TERMINAL_POLL_INTERVAL
                    };
                    poll.as_mut().reset(tokio::time::Instant::now() + next);
                }
            }
        }
    }

    async fn seed_initial_state(&mut self) -> Result<(), RunError> {
        let page = self.runner.client.messages(self.session).await?;
        let canonical = serde_json::to_vec(&page).map_err(|_| ApiClientError::Encode)?;
        self.last_messages = Some(canonical);
        self.messages.seed(&page)?;
        let _ = self
            .runner
            .emit_changed_permissions(self.session, &mut self.permissions, self.output)
            .await?;
        Ok(())
    }

    async fn sync_durable(&mut self, terminal: bool) -> Result<bool, RunError> {
        let page = self.runner.client.messages(self.session).await?;
        let canonical = serde_json::to_vec(&page).map_err(|_| ApiClientError::Encode)?;
        let messages_changed = self.last_messages.as_ref() != Some(&canonical);
        if messages_changed {
            self.last_messages = Some(canonical);
        }
        self.messages
            .publish(
                &self.runner.client,
                self.session,
                &page,
                terminal,
                self.output,
            )
            .await?;
        let permissions_changed = self
            .runner
            .emit_changed_permissions(self.session, &mut self.permissions, self.output)
            .await?;
        let changed = messages_changed || permissions_changed;
        if changed {
            if let Some(turn) = self.active_turn.as_mut() {
                turn.last_progress_at = tokio::time::Instant::now();
            }
        }
        Ok(changed)
    }

    /// Time spent waiting for the service to answer reads since `asked` is not
    /// time the turn was quiet.
    fn excuse_reads(&mut self, asked: tokio::time::Instant) {
        if let Some(turn) = self.active_turn.as_mut() {
            let now = tokio::time::Instant::now();
            turn.last_progress_at = now.min(turn.last_progress_at + (now - asked));
        }
    }

    fn has_unanswered_pending_permission(&self) -> bool {
        self.runner.auto == AutoReply::Off && has_pending_permission(&self.permissions.last)
    }

    async fn interrupt_active_turn(&mut self) -> Result<(), RunError> {
        if let Some(turn) = self.active_turn.as_mut() {
            turn.interrupt_requested = true;
            turn.interrupt_unanswered = false;
        }
        match self.runner.client.interrupt(self.session).await {
            Ok(()) => Ok(()),
            Err(error) if error.refused_status().is_some() => Ok(()),
            // The next poll asks again while the turn still runs; a service
            // that is gone fails that poll's reads.
            Err(ApiClientError::Transport(_) | ApiClientError::Local(_)) => {
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.interrupt_unanswered = true;
                }
                Ok(())
            }
            Err(error) => Err(RunError::Api(error)),
        }
    }

    async fn maybe_interrupt_blocked_close(&mut self) -> Result<(), RunError> {
        if !(self.closing || self.stdin_closed) {
            return Ok(());
        }
        let needs_interrupt = self.active_turn.as_ref().is_some_and(|turn| {
            turn.interrupt_unanswered
                || (!turn.interrupt_requested && self.has_unanswered_pending_permission())
        });
        if needs_interrupt {
            self.interrupt_active_turn().await?;
        }
        Ok(())
    }

    async fn handle_advisory(
        &mut self,
        event: Result<AdvisoryEvent, ApiClientError>,
        events: &mut crate::client::AdvisoryStream,
    ) -> Result<(), RunError> {
        match event {
            Ok(event) => self.on_event(&event).await,
            Err(_advisory_error) => {
                let asked = tokio::time::Instant::now();
                let changed = self.sync_durable(false).await?;
                self.reconnects.observe(changed);
                self.maybe_interrupt_blocked_close().await?;
                self.settle_if_inactive(None).await?;
                if self.is_done() {
                    return Ok(());
                }
                self.reconnects.reconnect()?;
                *events = subscribe_events(self.runner, self.session).await?;
                self.excuse_reads(asked);
                Ok(())
            }
        }
    }

    async fn on_event(&mut self, event: &AdvisoryEvent) -> Result<(), RunError> {
        if !event
            .session_id()
            .is_none_or(|candidate| candidate == self.session)
        {
            return Ok(());
        }
        if event.is_live_progress() {
            self.reconnects.observe(true);
            if let Some(turn) = self.active_turn.as_mut() {
                turn.last_progress_at = tokio::time::Instant::now();
            }
        } else if event.requires_durable_relist() {
            let changed = self.sync_durable(false).await?;
            self.reconnects.observe(changed);
            self.maybe_interrupt_blocked_close().await?;
        }
        if let Some(status) = turn_status_from_event(event) {
            self.settle_if_inactive(Some(status)).await?;
        }
        Ok(())
    }

    async fn settle_if_inactive(
        &mut self,
        terminal_hint: Option<TurnStatus>,
    ) -> Result<(), RunError> {
        let Some(turn) = self.active_turn.as_mut() else {
            return Ok(());
        };
        if let Some(activity) = self.runner.client.session_activity(self.session).await? {
            if activity.command_running {
                turn.last_progress_at = tokio::time::Instant::now();
                self.reconnects.observe(true);
            }
            self.runner.require_live_service().await?;
            return Ok(());
        }
        let Some(turn) = self.active_turn.take() else {
            return Ok(());
        };
        let messages = self.runner.client.messages(self.session).await?;
        let canonical = serde_json::to_vec(&messages).map_err(|_| ApiClientError::Encode)?;
        self.last_messages = Some(canonical);
        self.messages
            .publish(
                &self.runner.client,
                self.session,
                &messages,
                true,
                self.output,
            )
            .await?;
        let _ = self
            .runner
            .emit_changed_permissions(self.session, &mut self.permissions, self.output)
            .await?;
        let status = self
            .resolve_turn_status(&turn, terminal_hint, messages)
            .await?;
        self.output.machine(&TurnCompleteFrame {
            r#type: "turn_complete",
            session_id: self.session,
            status,
        })?;
        self.output.reset_stdout_window();
        Ok(())
    }

    async fn resolve_turn_status(
        &mut self,
        turn: &ActiveTurn,
        terminal_hint: Option<TurnStatus>,
        messages: grapt_api::SessionMessagesResponseDto,
    ) -> Result<TurnStatus, RunError> {
        match self
            .runner
            .since_admission(self.session, &turn.admitted_message_id, messages)
            .await?
        {
            Some(RunRows::Run(rows)) => Ok(classify_run_rows(
                &rows,
                terminal_hint,
                turn.interrupt_requested,
            )),
            Some(RunRows::Queued(notice)) => {
                emit_error(self.output, None, "not_run_yet", &notice)?;
                Ok(TurnStatus::Failed)
            }
            None => {
                if let Some(reason) = turn.queued_reason.as_deref() {
                    emit_error(
                        self.output,
                        None,
                        "not_run_yet",
                        &format!("Not run yet: {reason}."),
                    )?;
                } else {
                    emit_error(
                        self.output,
                        None,
                        "admission_unseen",
                        &format!(
                            "session {} history never showed admitted prompt {}",
                            self.session, turn.admitted_message_id
                        ),
                    )?;
                }
                Ok(TurnStatus::Failed)
            }
        }
    }
}

fn classify_run_rows(
    rows: &[grapt_api::wire::SessionMessageInfoDto],
    terminal_hint: Option<TurnStatus>,
    interrupt_requested: bool,
) -> TurnStatus {
    use grapt_api::wire::SessionMessageInfoDto;

    let has_execution_failure_notice = rows.iter().any(|row| {
        let SessionMessageInfoDto::System(system) = row else {
            return false;
        };
        system
            .metadata()
            .as_present()
            .and_then(|metadata| serde_json::to_value(metadata).ok())
            .is_some_and(|metadata| metadata["executionFailure"] == true)
    });
    if has_execution_failure_notice {
        return TurnStatus::Failed;
    }
    let mut saw_aborted = false;
    for row in rows {
        if let SessionMessageInfoDto::Assistant(assistant) = row {
            if let Some(error) = assistant.error().as_present() {
                if error.kind().get().as_str() == "aborted" {
                    saw_aborted = true;
                } else {
                    return TurnStatus::Failed;
                }
            }
        }
    }
    if saw_aborted {
        return TurnStatus::Interrupted;
    }
    if let Some(status) = terminal_hint {
        return status;
    }
    if interrupt_requested {
        TurnStatus::Interrupted
    } else {
        TurnStatus::Completed
    }
}

fn has_pending_permission(last_permissions: &Option<Vec<u8>>) -> bool {
    let Some(canonical) = last_permissions.as_ref() else {
        return false;
    };
    let Ok(rows) = serde_json::from_slice::<serde_json::Value>(canonical) else {
        return false;
    };
    rows["data"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|row| row["status"] == "pending")
}

async fn subscribe_events(
    runner: &Runner,
    session: &SessionId,
) -> Result<crate::client::AdvisoryStream, RunError> {
    if runner.auto != AutoReply::Off {
        runner.client.events_with_auto_reply(Some(session)).await
    } else {
        runner.client.events_with_approver(Some(session)).await
    }
    .map_err(RunError::from)
}

fn turn_status_from_event(event: &AdvisoryEvent) -> Option<TurnStatus> {
    match event.kind() {
        "session.execution.succeeded" => Some(TurnStatus::Completed),
        "session.execution.interrupted" => Some(TurnStatus::Interrupted),
        "session.execution.failed" => Some(TurnStatus::Failed),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
