//! Bidirectional NDJSON stdio streaming over an attached Session.

use std::io::{self, BufRead, Write};
use std::time::Duration;

use grapt_types::SessionId;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::jsonl::JsonlMessages;
use super::permission_stall::pending_permission_stall;
use super::{ProgressBound, RunError, RunRows, Runner, MAX_TERMINAL_POLLS, TERMINAL_POLL_INTERVAL};
use crate::{AdvisoryEvent, ApiClientError, AutoReply, BoundedOutput, OutputError};

pub(crate) const PROTOCOL: &str = "grapt.bidi.v1";
pub(crate) const MAX_LINE_BYTES: usize = crate::bounds::MAX_STDIN_RECORD_BYTES;
const STDIN_CHANNEL_CAPACITY: usize = 32;
const MAX_CORRELATION_ID_BYTES: usize = 256;
const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PermissionDecision {
    Once,
    Session,
    Always,
    Reject,
}

impl PermissionDecision {
    const fn as_wire(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Session => "session",
            Self::Always => "always",
            Self::Reject => "reject",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum StdinCommand {
    Prompt {
        #[serde(default)]
        id: Option<String>,
        text: String,
    },
    Interrupt {
        #[serde(default)]
        id: Option<String>,
    },
    Permission {
        #[serde(default)]
        id: Option<String>,
        request_id: String,
        decision: PermissionDecision,
        #[serde(default)]
        message: Option<String>,
    },
    Close {
        #[serde(default)]
        id: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum TurnStatus {
    Completed,
    Interrupted,
    Failed,
}

#[derive(Serialize)]
struct ReadyFrame<'a> {
    r#type: &'static str,
    protocol: &'static str,
    #[serde(serialize_with = "super::outcome::serialize_session")]
    session_id: &'a SessionId,
}

#[derive(Serialize)]
struct AckFrame<'a> {
    r#type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    command: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    queued: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

#[derive(Serialize)]
struct ErrorFrame<'a> {
    r#type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    code: &'static str,
    message: &'a str,
}

#[derive(Serialize)]
struct TurnCompleteFrame<'a> {
    r#type: &'static str,
    #[serde(serialize_with = "super::outcome::serialize_session")]
    session_id: &'a SessionId,
    status: TurnStatus,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StdinFrame {
    Line(Vec<u8>),
    Oversized { max_bytes: usize },
    IoError(io::ErrorKind),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParseCommandError {
    pub(crate) id: Option<String>,
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

#[derive(Deserialize)]
struct IdHint {
    #[serde(default)]
    id: Option<String>,
}

struct ActiveTurn {
    admitted_message_id: String,
    interrupt_requested: bool,
    queued_reason: Option<String>,
    last_progress_at: tokio::time::Instant,
}

struct BidiSession<'a, O, E> {
    runner: &'a Runner,
    session: &'a SessionId,
    messages: JsonlMessages,
    last_messages: Option<Vec<u8>>,
    last_permissions: Option<Vec<u8>>,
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
        last_permissions: None,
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
    result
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
                    let changed = self.sync_durable(false).await?;
                    if self.active_turn.is_some() {
                        self.reconnects.observe(changed);
                        self.maybe_interrupt_blocked_close().await?;
                        self.settle_if_inactive(None).await?;
                        if let Some(turn) = self.active_turn.as_ref() {
                            if turn.last_progress_at.elapsed()
                                >= TERMINAL_POLL_INTERVAL
                                    .saturating_mul(u32::from(MAX_TERMINAL_POLLS))
                            {
                                return Err(RunError::TerminalTimeout {
                                    maximum: MAX_TERMINAL_POLLS,
                                    pending: pending_permission_stall(
                                        &self.last_permissions,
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
            .emit_changed_permissions_with_policy(
                self.session,
                &mut self.last_permissions,
                self.output,
                true,
            )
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
            .emit(self.session, &page, terminal, self.output)?;
        let permissions_changed = self
            .runner
            .emit_changed_permissions_with_policy(
                self.session,
                &mut self.last_permissions,
                self.output,
                true,
            )
            .await?;
        let changed = messages_changed || permissions_changed;
        if changed {
            if let Some(turn) = self.active_turn.as_mut() {
                turn.last_progress_at = tokio::time::Instant::now();
            }
        }
        Ok(changed)
    }

    fn has_unanswered_pending_permission(&self) -> bool {
        self.runner.auto == AutoReply::Off && has_pending_permission(&self.last_permissions)
    }

    async fn interrupt_active_turn(&mut self) -> Result<(), RunError> {
        if let Some(turn) = self.active_turn.as_mut() {
            turn.interrupt_requested = true;
        }
        match self.runner.client.interrupt(self.session).await {
            Ok(()) | Err(ApiClientError::Status(_)) => Ok(()),
            Err(error) => Err(RunError::Api(error)),
        }
    }

    async fn maybe_interrupt_blocked_close(&mut self) -> Result<(), RunError> {
        if !(self.closing || self.stdin_closed) {
            return Ok(());
        }
        let needs_interrupt = self
            .active_turn
            .as_ref()
            .is_some_and(|turn| !turn.interrupt_requested)
            && self.has_unanswered_pending_permission();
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
                *events = subscribe_events(self.runner, self.session).await?;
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
        if event.is_output_delta() {
            let has_delta = event.has_output_delta();
            self.reconnects.observe(has_delta);
            if has_delta {
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.last_progress_at = tokio::time::Instant::now();
                }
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
        if self.active_turn.is_none() || self.runner.client.session_active(self.session).await? {
            return Ok(());
        }
        let Some(turn) = self.active_turn.take() else {
            return Ok(());
        };
        let messages = self.runner.client.messages(self.session).await?;
        let canonical = serde_json::to_vec(&messages).map_err(|_| ApiClientError::Encode)?;
        self.last_messages = Some(canonical);
        self.messages
            .emit(self.session, &messages, true, self.output)?;
        let _ = self
            .runner
            .emit_changed_permissions_with_policy(
                self.session,
                &mut self.last_permissions,
                self.output,
                true,
            )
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

    async fn handle_stdin_closed(&mut self) -> Result<(), RunError> {
        let unexpected_eof = !self.closing;
        self.stdin_closed = true;
        self.closing = true;
        if self.active_turn.is_some() {
            let already_interrupted = self
                .active_turn
                .as_ref()
                .is_some_and(|turn| turn.interrupt_requested);
            if !already_interrupted && (unexpected_eof || self.has_unanswered_pending_permission())
            {
                self.interrupt_active_turn().await?;
            }
            self.settle_if_inactive(None).await?;
        }
        Ok(())
    }

    async fn handle_stdin_event(&mut self, frame: Option<StdinFrame>) -> Result<(), RunError> {
        let Some(frame) = frame else {
            return self.handle_stdin_closed().await;
        };
        let line = match frame {
            StdinFrame::Line(bytes) => bytes,
            StdinFrame::Oversized { max_bytes } => {
                return emit_error(
                    self.output,
                    None,
                    "line_too_large",
                    &format!("stdin line exceeded {max_bytes}-byte bound"),
                );
            }
            StdinFrame::IoError(kind) => {
                emit_error(
                    self.output,
                    None,
                    "stdin_io_error",
                    &format!("stdin read failed: {kind:?}"),
                )?;
                return self.handle_stdin_closed().await;
            }
        };
        let command = match parse_stdin_command(&line) {
            Ok(Some(command)) => command,
            Ok(None) => return Ok(()),
            Err(error) => {
                return emit_error(self.output, error.id.as_deref(), error.code, &error.message);
            }
        };
        match command {
            StdinCommand::Prompt { id, text } => self.handle_prompt(id, text).await,
            StdinCommand::Interrupt { id } => self.handle_interrupt(id).await,
            StdinCommand::Permission {
                id,
                request_id,
                decision,
                message,
            } => {
                self.handle_permission(id, request_id, decision, message)
                    .await
            }
            StdinCommand::Close { id } => {
                self.closing = true;
                emit_ack(self.output, id.as_deref(), "close", None, None)?;
                if self.active_turn.is_some() {
                    let _ = self.sync_durable(false).await?;
                    self.maybe_interrupt_blocked_close().await?;
                    self.settle_if_inactive(None).await?;
                }
                Ok(())
            }
        }
    }

    async fn handle_prompt(&mut self, id: Option<String>, text: String) -> Result<(), RunError> {
        if self.closing {
            return emit_error(
                self.output,
                id.as_deref(),
                "closing",
                "session is closing; no new prompts accepted",
            );
        }
        if text.trim().is_empty() {
            return emit_error(
                self.output,
                id.as_deref(),
                "invalid_prompt",
                "prompt text must not be empty",
            );
        }
        self.settle_if_inactive(None).await?;
        if self.active_turn.is_some() {
            return emit_error(
                self.output,
                id.as_deref(),
                "turn_active",
                "a turn is already active; wait for turn_complete or send interrupt",
            );
        }
        match self.runner.client.prompt(self.session, text).await {
            Ok(accepted) => {
                let admitted_message_id = accepted.data().get().id().get().as_inner().to_string();
                let queued_reason = accepted
                    .queued()
                    .as_present()
                    .map(|queued| queued.reason().get().as_str().to_owned());
                self.output.reset_stdout_window();
                self.reconnects = ProgressBound::default();
                self.active_turn = Some(ActiveTurn {
                    admitted_message_id,
                    interrupt_requested: false,
                    queued_reason: queued_reason.clone(),
                    last_progress_at: tokio::time::Instant::now(),
                });
                emit_ack(
                    self.output,
                    id.as_deref(),
                    "prompt",
                    queued_reason.is_some().then_some(true),
                    queued_reason.as_deref(),
                )?;
                Ok(())
            }
            Err(ApiClientError::PromptBound) => emit_error(
                self.output,
                id.as_deref(),
                "prompt_too_large",
                "prompt text exceeds server bound",
            ),
            Err(ApiClientError::Status(status)) => emit_error(
                self.output,
                id.as_deref(),
                "prompt_rejected",
                &format!("service rejected prompt ({status})"),
            ),
            Err(error) => Err(RunError::Api(error)),
        }
    }

    async fn handle_interrupt(&mut self, id: Option<String>) -> Result<(), RunError> {
        match self.runner.client.interrupt(self.session).await {
            Ok(()) => {
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.interrupt_requested = true;
                }
                emit_ack(self.output, id.as_deref(), "interrupt", None, None)
            }
            Err(ApiClientError::Status(status)) => emit_error(
                self.output,
                id.as_deref(),
                "interrupt_rejected",
                &format!("service rejected interrupt ({status})"),
            ),
            Err(error) => Err(RunError::Api(error)),
        }
    }

    async fn handle_permission(
        &mut self,
        id: Option<String>,
        request_id: String,
        decision: PermissionDecision,
        message: Option<String>,
    ) -> Result<(), RunError> {
        let Ok(permission) = grapt_client::api::route::permission(&request_id) else {
            return emit_error(
                self.output,
                id.as_deref(),
                "invalid_permission_id",
                "permission request_id is invalid",
            );
        };
        match self
            .runner
            .client
            .reply_permission(
                self.session,
                &permission,
                decision.as_wire(),
                message.as_deref(),
            )
            .await
        {
            Ok(()) => emit_ack(self.output, id.as_deref(), "permission", None, None),
            Err(ApiClientError::Status(status)) => emit_error(
                self.output,
                id.as_deref(),
                "permission_rejected",
                &format!("service rejected permission reply ({status})"),
            ),
            Err(error) => Err(RunError::Api(error)),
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

fn terminal_error_code(error: &RunError) -> &'static str {
    match error {
        RunError::Output(OutputError::StdoutBytes { .. } | OutputError::StdoutRecords { .. }) => {
            "output_bound"
        }
        RunError::SseReconnectBound { .. } => "sse_reconnect_bound",
        RunError::TerminalTimeout { .. } => "terminal_timeout",
        RunError::Api(_) => "service_error",
        _ => "session_error",
    }
}

fn emit_terminal_error<O: Write, E: Write>(output: &mut BoundedOutput<O, E>, error: &RunError) {
    output.reset_stdout_window();
    let code = terminal_error_code(error);
    let message = error.to_string();
    if matches!(
        emit_error(output, None, code, &message),
        Err(RunError::Output(OutputError::StdoutBytes { .. }))
    ) {
        output.reset_stdout_window();
        let _ = emit_error(output, None, code, "session terminated");
    }
}

fn emit_ack<O: Write, E: Write>(
    output: &mut BoundedOutput<O, E>,
    id: Option<&str>,
    command: &'static str,
    queued: Option<bool>,
    reason: Option<&str>,
) -> Result<(), RunError> {
    output.machine(&AckFrame {
        r#type: "ack",
        id,
        command,
        queued,
        reason,
    })?;
    Ok(())
}

fn emit_error<O: Write, E: Write>(
    output: &mut BoundedOutput<O, E>,
    id: Option<&str>,
    code: &'static str,
    message: &str,
) -> Result<(), RunError> {
    output.machine(&ErrorFrame {
        r#type: "error",
        id,
        code,
        message,
    })?;
    Ok(())
}

pub(crate) fn parse_stdin_command(line: &[u8]) -> Result<Option<StdinCommand>, ParseCommandError> {
    if line.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(None);
    }
    match serde_json::from_slice::<StdinCommand>(line) {
        Ok(command) => Ok(Some(command)),
        Err(error) => {
            let valid_json = serde_json::from_slice::<serde_json::Value>(line).is_ok();
            let id = if valid_json { extract_id(line) } else { None };
            let (code, message) = if valid_json {
                ("invalid_command", error.to_string())
            } else {
                ("invalid_json", "malformed JSON frame".to_owned())
            };
            Err(ParseCommandError { id, code, message })
        }
    }
}

fn extract_id(line: &[u8]) -> Option<String> {
    serde_json::from_slice::<IdHint>(line)
        .ok()
        .and_then(|hint| hint.id)
        .filter(|id| id.len() <= MAX_CORRELATION_ID_BYTES)
}

fn spawn_stdin_reader(max_bytes: usize) -> Result<mpsc::Receiver<StdinFrame>, RunError> {
    let (tx, rx) = mpsc::channel(STDIN_CHANNEL_CAPACITY);
    std::thread::Builder::new()
        .name("grapt-bidi-stdin".to_owned())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            while let Some(frame) = read_bounded_line(&mut stdin, max_bytes) {
                let stop = matches!(frame, StdinFrame::IoError(_));
                if tx.blocking_send(frame).is_err() || stop {
                    break;
                }
            }
        })
        .map_err(|error| RunError::StdinReader(error.kind()))?;
    Ok(rx)
}

/// Read one newline-delimited frame without allocating past `max_bytes`.
/// When a line exceeds `max_bytes`, drain through the next `\n` (or EOF)
/// and report [`StdinFrame::Oversized`] so subsequent frames stay aligned.
pub(crate) fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Option<StdinFrame> {
    let mut line = Vec::new();
    loop {
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Some(StdinFrame::IoError(error.kind())),
        };
        if buf.is_empty() {
            if line.is_empty() {
                return None;
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Some(StdinFrame::Line(line));
        }
        if let Some(pos) = buf.iter().position(|&byte| byte == b'\n') {
            if line.len().saturating_add(pos) > max_bytes {
                reader.consume(pos + 1);
                return Some(StdinFrame::Oversized { max_bytes });
            }
            line.extend_from_slice(&buf[..pos]);
            reader.consume(pos + 1);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Some(StdinFrame::Line(line));
        }
        if line.len().saturating_add(buf.len()) > max_bytes {
            let len = buf.len();
            reader.consume(len);
            line.clear();
            line.shrink_to_fit();
            return Some(drain_to_newline(reader, max_bytes));
        }
        let len = buf.len();
        line.extend_from_slice(buf);
        reader.consume(len);
    }
}

fn drain_to_newline<R: BufRead>(reader: &mut R, max_bytes: usize) -> StdinFrame {
    loop {
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return StdinFrame::IoError(error.kind()),
        };
        if buf.is_empty() {
            return StdinFrame::Oversized { max_bytes };
        }
        if let Some(pos) = buf.iter().position(|&byte| byte == b'\n') {
            reader.consume(pos + 1);
            return StdinFrame::Oversized { max_bytes };
        }
        let len = buf.len();
        reader.consume(len);
    }
}

#[cfg(test)]
mod tests;
