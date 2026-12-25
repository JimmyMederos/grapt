//! Bidirectional stdio JSONL mode (`grapt run --bidi-stdio`).

use std::collections::VecDeque;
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
    STDIN_CHANNEL_CAPACITY,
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

enum ObserverRead<T> {
    Ready(T),
    /// An idle session received `close` or EOF while awaiting an observer read.
    IdleClosed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BufferedKind {
    Prompt,
    Permission,
    Other,
}

struct BufferedFrame {
    frame: Option<StdinFrame>,
    kind: BufferedKind,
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
    rx_eof: bool,
    in_permission_reply: bool,
    preparing_prompt: bool,
    rx: mpsc::Receiver<StdinFrame>,
    buffered_frames: VecDeque<BufferedFrame>,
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
        rx_eof: false,
        in_permission_reply: false,
        preparing_prompt: false,
        rx,
        buffered_frames: VecDeque::new(),
        output,
    };
    let result = state.run_loop(events).await;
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
        self.closing
            && self.active_turn.is_none()
            && !self.preparing_prompt
            && self.buffered_frames.is_empty()
    }

    /// Whether a prompt is currently in pre-admission setup (`settle_if_inactive`)
    /// or queued in `buffered_frames`, so incoming control frames (`interrupt`,
    /// `permission`, `close`, EOF, and `IoError`) must defer behind it in FIFO
    /// order regardless of whether `active_turn` is still `Some` or `None`.
    ///
    /// Buffered `permission` replies (queued while another permission reply is
    /// in flight) do not trigger deferral, so `interrupt` / `close` / EOF stay
    /// responsive whenever no prompt or previously deferred frame is pending.
    fn defer_control(&self) -> bool {
        self.preparing_prompt
            || self
                .buffered_frames
                .iter()
                .any(|entry| entry.kind != BufferedKind::Permission)
    }

    /// Await an observer request while continuing to accept stdin control
    /// frames (`interrupt`, `permission`, `close`, and EOF). Non-control frames
    /// are queued in arrival order and processed once the read returns.
    ///
    /// Wait time spent on the request is excused from the active turn's quiet
    /// timeout, excluding time spent handling stdin frames (interrupt POSTs are
    /// never excused; permission replies excuse their own wait).
    async fn await_observer<T, F>(
        &mut self,
        allow_idle_close: bool,
        read: F,
    ) -> Result<ObserverRead<T>, RunError>
    where
        F: std::future::Future<Output = Result<T, RunError>>,
    {
        let asked = tokio::time::Instant::now();
        let mut excluded = Duration::ZERO;
        let mut read = Box::pin(read);
        loop {
            tokio::select! {
                result = &mut read => {
                    self.excuse_duration(asked.elapsed().saturating_sub(excluded));
                    return result.map(ObserverRead::Ready);
                }
                frame = self.rx.recv(),
                    if !self.stdin_closed
                        && !self.rx_eof
                        && self.buffered_frames.len() < STDIN_CHANNEL_CAPACITY =>
                {
                    let started = tokio::time::Instant::now();
                    Box::pin(self.handle_stdin_while_waiting(frame)).await?;
                    excluded = excluded.saturating_add(started.elapsed());
                    if allow_idle_close && self.is_done() {
                        return Ok(ObserverRead::IdleClosed);
                    }
                }
            }
        }
    }

    async fn run_loop(
        &mut self,
        mut events: crate::client::AdvisoryStream,
    ) -> Result<(), RunError> {
        if !self.seed_initial_state().await? {
            return Ok(());
        }
        let poll = tokio::time::sleep(TERMINAL_POLL_INTERVAL);
        tokio::pin!(poll);
        loop {
            while let Some(entry) = self.buffered_frames.pop_front() {
                let was_inactive = self.active_turn.is_none();
                Box::pin(self.handle_stdin_event(entry.frame)).await?;
                if was_inactive && self.active_turn.is_some() {
                    poll.as_mut()
                        .reset(tokio::time::Instant::now() + ACTIVE_POLL_INTERVAL);
                }
                if self.is_done() {
                    return Ok(());
                }
            }
            if self.is_done() {
                return Ok(());
            }
            tokio::select! {
                frame = self.rx.recv(), if !self.stdin_closed && !self.rx_eof => {
                    if frame.is_none() {
                        self.rx_eof = true;
                    }
                    let was_inactive = self.active_turn.is_none();
                    Box::pin(self.handle_stdin_event(frame)).await?;
                    if was_inactive && self.active_turn.is_some() {
                        poll.as_mut().reset(tokio::time::Instant::now() + ACTIVE_POLL_INTERVAL);
                    }
                    if self.is_done() {
                        return Ok(());
                    }
                }
                event = events.next() => {
                    Box::pin(self.handle_advisory(event, &mut events)).await?;
                    if self.is_done() {
                        return Ok(());
                    }
                }
                () = &mut poll => {
                    let changed = self.sync_durable(false).await?;
                    if self.is_done() {
                        return Ok(());
                    }
                    if self.active_turn.is_some() {
                        self.reconnects.observe(changed);
                        self.maybe_interrupt_blocked_close().await?;
                        self.settle_if_inactive(None).await?;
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
                        self.runner.require_live_service().await?;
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

    async fn seed_initial_state(&mut self) -> Result<bool, RunError> {
        let runner = self.runner;
        let session = self.session;
        let page = match self
            .await_observer(false, async {
                runner
                    .client
                    .messages(session)
                    .await
                    .map_err(RunError::from)
            })
            .await?
        {
            ObserverRead::Ready(page) => page,
            ObserverRead::IdleClosed => return Ok(false),
        };
        let canonical = serde_json::to_vec(&page).map_err(|_| ApiClientError::Encode)?;
        self.last_messages = Some(canonical);
        self.messages.seed(&page)?;
        Ok(matches!(
            self.sync_permissions(false).await?,
            ObserverRead::Ready(_)
        ))
    }

    async fn sync_permissions(
        &mut self,
        allow_idle_close: bool,
    ) -> Result<ObserverRead<bool>, RunError> {
        let runner = self.runner;
        let session = self.session;
        let permissions = match self
            .await_observer(allow_idle_close, async {
                runner
                    .client
                    .session_permissions(session)
                    .await
                    .map_err(RunError::from)
            })
            .await?
        {
            ObserverRead::Ready(permissions) => permissions,
            ObserverRead::IdleClosed => return Ok(ObserverRead::IdleClosed),
        };
        let canonical = serde_json::to_vec(&permissions).map_err(|_| ApiClientError::Encode)?;
        if self.permissions.last.as_ref() == Some(&canonical) {
            return Ok(ObserverRead::Ready(false));
        }
        if !permissions.data().get().as_slice().is_empty() {
            super::progress(
                self.output,
                &permissions,
                &format!("pending permissions for {}", self.session),
            )?;
            if self.runner.auto != AutoReply::Off {
                let plan = self.runner.plan_auto_replies(&permissions)?;
                for permission in plan.approved {
                    let reply = match self
                        .await_observer(false, async {
                            Ok(runner
                                .client
                                .reply_permission(session, &permission, "once", None)
                                .await)
                        })
                        .await?
                    {
                        ObserverRead::Ready(reply) => reply,
                        ObserverRead::IdleClosed => return Ok(ObserverRead::IdleClosed),
                    };
                    let _ = super::observe::settled(reply)?;
                }
                let mut first = None;
                for (permission, request, refusal) in plan.rejected {
                    let reply = match self
                        .await_observer(false, async {
                            Ok(runner
                                .client
                                .reply_permission(session, &permission, "reject", Some(&refusal))
                                .await)
                        })
                        .await?
                    {
                        ObserverRead::Ready(reply) => reply,
                        ObserverRead::IdleClosed => return Ok(ObserverRead::IdleClosed),
                    };
                    if super::observe::settled(reply)? == super::observe::Settled::ByThisReply {
                        self.output.diagnostic(&refusal)?;
                        first.get_or_insert(request);
                    }
                }
                self.permissions.refused = self.permissions.refused.take().or(first);
            }
        }
        self.permissions.last = Some(canonical);
        Ok(ObserverRead::Ready(true))
    }

    async fn sync_durable(&mut self, terminal: bool) -> Result<bool, RunError> {
        let allow_idle_close = !terminal && self.active_turn.is_none();
        let runner = self.runner;
        let session = self.session;
        let page = match self
            .await_observer(allow_idle_close, async {
                runner
                    .client
                    .messages(session)
                    .await
                    .map_err(RunError::from)
            })
            .await?
        {
            ObserverRead::Ready(page) => page,
            ObserverRead::IdleClosed => return Ok(false),
        };
        let canonical = serde_json::to_vec(&page).map_err(|_| ApiClientError::Encode)?;
        let messages_changed = self.last_messages.as_ref() != Some(&canonical);
        if messages_changed {
            self.last_messages = Some(canonical);
        }
        let asked = tokio::time::Instant::now();
        self.messages
            .publish(
                &self.runner.client,
                self.session,
                &page,
                terminal,
                self.output,
            )
            .await?;
        self.excuse_duration(asked.elapsed());
        let permissions_changed = match self.sync_permissions(allow_idle_close).await? {
            ObserverRead::Ready(changed) => changed,
            ObserverRead::IdleClosed => return Ok(false),
        };
        let changed = messages_changed || permissions_changed;
        if changed {
            if let Some(turn) = self.active_turn.as_mut() {
                turn.last_progress_at = tokio::time::Instant::now();
            }
        }
        Ok(changed)
    }

    /// Time spent waiting for the service to answer reads or permission replies
    /// is not time the turn was quiet.
    fn excuse_duration(&mut self, waited: Duration) {
        if let Some(turn) = self.active_turn.as_mut() {
            let now = tokio::time::Instant::now();
            turn.last_progress_at = turn
                .last_progress_at
                .checked_add(waited)
                .map_or(now, |shifted| shifted.min(now));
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
            // The next poll asks again while the turn still runs; a service
            // that is gone fails that poll's reads.
            Err(error) if is_transient_interrupt_failure(&error) => {
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.interrupt_unanswered = true;
                }
                Ok(())
            }
            Err(error) if error.refused_status().is_some() => Ok(()),
            Err(error) => Err(RunError::Api(error)),
        }
    }

    async fn maybe_interrupt_blocked_close(&mut self) -> Result<(), RunError> {
        if !(self.closing || self.stdin_closed) || self.in_permission_reply {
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
                let changed = self.sync_durable(false).await?;
                self.reconnects.observe(changed);
                self.maybe_interrupt_blocked_close().await?;
                self.settle_if_inactive(None).await?;
                if self.is_done() {
                    return Ok(());
                }
                self.reconnects.reconnect()?;
                let runner = self.runner;
                let session = self.session;
                let allow_idle_close = self.active_turn.is_none();
                if let ObserverRead::Ready(stream) = self
                    .await_observer(allow_idle_close, subscribe_events(runner, session))
                    .await?
                {
                    *events = stream;
                }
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
        if self.active_turn.is_none() {
            return Ok(());
        }
        let runner = self.runner;
        let session = self.session;
        let activity = match self
            .await_observer(false, async {
                runner
                    .client
                    .session_activity(session)
                    .await
                    .map_err(RunError::from)
            })
            .await?
        {
            ObserverRead::Ready(activity) => activity,
            ObserverRead::IdleClosed => return Ok(()),
        };
        if let Some(activity) = activity {
            if activity.command_running {
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.last_progress_at = tokio::time::Instant::now();
                }
                self.reconnects.observe(true);
            }
            self.runner.require_live_service().await?;
            return Ok(());
        }
        let Some(turn) = self.active_turn.take() else {
            return Ok(());
        };
        let messages = match self
            .await_observer(false, async {
                runner
                    .client
                    .messages(session)
                    .await
                    .map_err(RunError::from)
            })
            .await?
        {
            ObserverRead::Ready(messages) => messages,
            ObserverRead::IdleClosed => return Ok(()),
        };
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
        let _ = self.sync_permissions(false).await?;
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
        let runner = self.runner;
        let session = self.session;
        let admitted = &turn.admitted_message_id;
        let rows = match self
            .await_observer(false, async {
                runner.since_admission(session, admitted, messages).await
            })
            .await?
        {
            ObserverRead::Ready(rows) => rows,
            ObserverRead::IdleClosed => None,
        };
        match rows {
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

fn is_transient_interrupt_failure(error: &ApiClientError) -> bool {
    matches!(
        error,
        ApiClientError::Transport(_) | ApiClientError::Local(_)
    ) || matches!(
        error.refused_status(),
        Some(
            http::StatusCode::BAD_GATEWAY
                | http::StatusCode::SERVICE_UNAVAILABLE
                | http::StatusCode::GATEWAY_TIMEOUT
        )
    )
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
