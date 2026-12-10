//! Bidirectional NDJSON stdio streaming over an attached Session.

use std::io::{self, BufRead, Write};
use std::time::Duration;

use grapt_types::SessionId;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::jsonl::JsonlMessages;
use super::{ProgressBound, RunError, RunRows, Runner, TERMINAL_POLL_INTERVAL};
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
    terminal_hint: Option<TurnStatus>,
    interrupt_requested: bool,
}

struct BidiSession<'a, O, E> {
    runner: &'a Runner,
    session: &'a SessionId,
    messages: JsonlMessages,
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
    let rx = spawn_stdin_reader(MAX_LINE_BYTES)?;
    run_with_frames(runner, session, rx, output).await
}

async fn run_with_frames<O: Write, E: Write>(
    runner: &Runner,
    session: SessionId,
    rx: mpsc::Receiver<StdinFrame>,
    output: &mut BoundedOutput<O, E>,
) -> Result<(), RunError> {
    runner.configure_session(&session).await?;
    let events = subscribe_events(runner, &session).await?;
    output.machine(&ReadyFrame {
        r#type: "ready",
        protocol: PROTOCOL,
        session_id: &session,
    })?;
    let mut state = BidiSession {
        runner,
        session: &session,
        messages: JsonlMessages::default(),
        last_permissions: None,
        reconnects: ProgressBound::default(),
        active_turn: None,
        closing: false,
        stdin_closed: false,
        output,
    };
    let result = state.run_loop(events, rx).await;
    if matches!(result, Err(RunError::Output(OutputError::BrokenPipe)))
        && state.active_turn.is_some()
    {
        let _ = runner.client.interrupt(&session).await;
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
        self.sync_durable(false).await?;
        let poll = tokio::time::sleep(TERMINAL_POLL_INTERVAL);
        tokio::pin!(poll);
        loop {
            tokio::select! {
                frame = rx.recv(), if !self.stdin_closed => {
                    self.handle_stdin_event(frame).await?;
                    if self.active_turn.is_some() {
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
                    self.sync_durable(false).await?;
                    self.reconnects.observe(true);
                    self.settle_if_inactive().await?;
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

    async fn sync_durable(&mut self, terminal: bool) -> Result<(), RunError> {
        let page = self.runner.client.messages(self.session).await?;
        self.messages
            .emit(self.session, &page, terminal, self.output)?;
        let _ = self
            .runner
            .emit_changed_permissions(self.session, &mut self.last_permissions, self.output)
            .await?;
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
                self.sync_durable(false).await?;
                self.settle_if_inactive().await?;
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
            self.reconnects.observe(event.has_output_delta());
        } else if event.requires_durable_relist() {
            self.sync_durable(false).await?;
            self.reconnects.observe(true);
        }
        if let Some(status) = turn_status_from_event(event) {
            if let Some(turn) = self.active_turn.as_mut() {
                turn.terminal_hint = Some(status);
            }
            self.settle_if_inactive().await?;
        }
        Ok(())
    }

    async fn settle_if_inactive(&mut self) -> Result<(), RunError> {
        if self.active_turn.is_none() || self.runner.client.session_active(self.session).await? {
            return Ok(());
        }
        let Some(turn) = self.active_turn.take() else {
            return Ok(());
        };
        let messages = self.runner.client.messages(self.session).await?;
        self.messages
            .emit(self.session, &messages, true, self.output)?;
        let _ = self
            .runner
            .emit_changed_permissions(self.session, &mut self.last_permissions, self.output)
            .await?;
        let status = self.resolve_turn_status(&turn, messages).await?;
        self.output.machine(&TurnCompleteFrame {
            r#type: "turn_complete",
            session_id: self.session,
            status,
        })?;
        Ok(())
    }

    async fn resolve_turn_status(
        &self,
        turn: &ActiveTurn,
        messages: grapt_api::SessionMessagesResponseDto,
    ) -> Result<TurnStatus, RunError> {
        if let Some(status) = turn.terminal_hint {
            return Ok(status);
        }
        let failed = match self
            .runner
            .since_admission(self.session, &turn.admitted_message_id, messages)
            .await?
        {
            Some(RunRows::Run(rows)) => crate::render::execution_failure(&rows).is_some(),
            Some(RunRows::Queued(_)) | None => false,
        };
        Ok(if failed {
            TurnStatus::Failed
        } else if turn.interrupt_requested {
            TurnStatus::Interrupted
        } else {
            TurnStatus::Completed
        })
    }

    async fn handle_stdin_event(&mut self, frame: Option<StdinFrame>) -> Result<(), RunError> {
        let Some(frame) = frame else {
            self.stdin_closed = true;
            self.closing = true;
            return Ok(());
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
                self.stdin_closed = true;
                self.closing = true;
                return emit_error(
                    self.output,
                    None,
                    "stdin_io_error",
                    &format!("stdin read failed: {kind:?}"),
                );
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
                emit_ack(self.output, id.as_deref(), "close")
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
        match self.runner.client.prompt(self.session, text).await {
            Ok(accepted) => {
                if let Some(queued) = accepted.queued().as_present() {
                    return emit_error(
                        self.output,
                        id.as_deref(),
                        "not_run_yet",
                        &format!("Not run yet: {}.", queued.reason().get().as_str()),
                    );
                }
                emit_ack(self.output, id.as_deref(), "prompt")?;
                self.active_turn = Some(ActiveTurn {
                    admitted_message_id: accepted.data().get().id().get().as_inner().to_string(),
                    terminal_hint: None,
                    interrupt_requested: false,
                });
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
                emit_ack(self.output, id.as_deref(), "interrupt")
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
        let Ok(permission) = crate::client::route::permission(&request_id) else {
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
            Ok(()) => emit_ack(self.output, id.as_deref(), "permission"),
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

fn emit_ack<O: Write, E: Write>(
    output: &mut BoundedOutput<O, E>,
    id: Option<&str>,
    command: &'static str,
) -> Result<(), RunError> {
    output.machine(&AckFrame {
        r#type: "ack",
        id,
        command,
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
mod tests {
    use std::io::{BufReader, Cursor};

    use super::{
        parse_stdin_command, read_bounded_line, PermissionDecision, StdinCommand, StdinFrame,
    };
    use crate::command::completions::Shell;
    use crate::{CliCommand, CommandError, OutputMode, PromptSource};

    #[test]
    fn oversized_line_drains_without_losing_next_frame() {
        let mut raw = vec![b'x'; 128];
        raw.push(b'\n');
        raw.extend_from_slice(b"{\"type\":\"close\",\"id\":\"c1\"}\r\n");
        let mut reader = BufReader::with_capacity(16, Cursor::new(raw));
        assert_eq!(
            read_bounded_line(&mut reader, 32),
            Some(StdinFrame::Oversized { max_bytes: 32 })
        );
        assert_eq!(
            read_bounded_line(&mut reader, 32),
            Some(StdinFrame::Line(
                b"{\"type\":\"close\",\"id\":\"c1\"}".to_vec()
            ))
        );
        assert_eq!(read_bounded_line(&mut reader, 32), None);
    }

    #[test]
    fn unbounded_no_newline_stream_drains_to_eof_without_oom() {
        let mut reader = BufReader::with_capacity(16, Cursor::new(vec![b'a'; 1024]));
        assert_eq!(
            read_bounded_line(&mut reader, 64),
            Some(StdinFrame::Oversized { max_bytes: 64 })
        );
        assert_eq!(read_bounded_line(&mut reader, 64), None);
    }

    #[test]
    fn protocol_parsing_accepts_all_commands_and_rejects_unknown_fields() {
        assert_eq!(parse_stdin_command(b"   \t  "), Ok(None));
        assert_eq!(
            parse_stdin_command(br#"{"type":"prompt","id":"p1","text":"hello"}"#),
            Ok(Some(StdinCommand::Prompt {
                id: Some("p1".to_owned()),
                text: "hello".to_owned(),
            }))
        );
        assert_eq!(
            parse_stdin_command(br#"{"type":"interrupt"}"#),
            Ok(Some(StdinCommand::Interrupt { id: None }))
        );
        for (raw, expected) in [
            ("once", PermissionDecision::Once),
            ("session", PermissionDecision::Session),
            ("always", PermissionDecision::Always),
            ("reject", PermissionDecision::Reject),
        ] {
            let frame = format!(
                r#"{{"type":"permission","id":"k1","request_id":"per_1","decision":"{raw}"}}"#
            );
            assert_eq!(
                parse_stdin_command(frame.as_bytes()),
                Ok(Some(StdinCommand::Permission {
                    id: Some("k1".to_owned()),
                    request_id: "per_1".to_owned(),
                    decision: expected,
                    message: None,
                }))
            );
        }
        assert_eq!(
            parse_stdin_command(br#"{"type":"close","id":"c1"}"#),
            Ok(Some(StdinCommand::Close {
                id: Some("c1".to_owned()),
            }))
        );

        let bad_json = parse_stdin_command(b"{broken");
        assert!(matches!(
            bad_json,
            Err(error) if error.code == "invalid_json" && error.id.is_none()
        ));
        let unknown_field = parse_stdin_command(br#"{"type":"close","id":"x1","unexpected":true}"#);
        assert!(matches!(
            unknown_field,
            Err(error) if error.code == "invalid_command" && error.id.as_deref() == Some("x1")
        ));
        let unknown_type = parse_stdin_command(br#"{"type":"bogus","id":"x2"}"#);
        assert!(matches!(
            unknown_type,
            Err(error) if error.code == "invalid_command" && error.id.as_deref() == Some("x2")
        ));
    }

    #[test]
    fn cli_flag_validation_and_completions_cover_bidi_stdio() -> Result<(), CommandError> {
        let parsed = CliCommand::parse([
            "run",
            "--bidi-stdio",
            "--jsonl",
            "--new",
            "--mode",
            "plan",
            "--inspect",
            "--auto",
        ])?;
        assert!(matches!(
            parsed,
            CliCommand::Run {
                prompt: PromptSource::BidiStdio,
                output: OutputMode::Jsonl,
                ..
            }
        ));
        for invalid in [
            vec!["run", "--bidi-stdio"],
            vec!["run", "--bidi-stdio", "--json"],
            vec!["run", "--bidi-stdio", "--jsonl", "positional"],
            vec!["run", "--bidi-stdio", "--jsonl", "--prompt", "hi"],
            vec!["run", "--bidi-stdio", "--jsonl", "--stdin"],
            vec!["run", "--bidi-stdio", "--jsonl", "--background"],
            vec!["run", "--bidi-stdio", "--jsonl", "--resident"],
            vec!["run", "--bidi-stdio", "--jsonl", "--ephemeral"],
            vec!["run", "--bidi-stdio", "--jsonl", "--output-schema", "{}"],
            vec!["run", "--bidi-stdio", "--jsonl", "--max-steps", "2"],
            vec!["run", "--bidi-stdio", "--jsonl", "--max-budget-usd", "1.0"],
        ] {
            assert!(CliCommand::parse(invalid.clone()).is_err(), "{invalid:?}");
        }
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish, Shell::PowerShell] {
            let script = shell.script();
            assert!(
                script.contains("bidi-stdio"),
                "{shell:?} missing --bidi-stdio completion"
            );
        }
        Ok(())
    }
}
