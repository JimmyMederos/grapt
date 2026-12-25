//! Bidirectional stdio protocol frames, bounded line reading, and command parsing.

use std::io::{self, BufRead, Write};

use grapt_types::SessionId;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::run::RunError;
use crate::{BoundedOutput, OutputError};

pub(crate) const PROTOCOL: &str = "grapt.bidi.v1";
pub(crate) const MAX_LINE_BYTES: usize = crate::bounds::MAX_STDIN_RECORD_BYTES;
pub(super) const STDIN_CHANNEL_CAPACITY: usize = 32;
const MAX_CORRELATION_ID_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PermissionDecision {
    Once,
    Session,
    Always,
    Reject,
}

impl PermissionDecision {
    pub(super) const fn as_wire(self) -> &'static str {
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
pub(super) enum TurnStatus {
    Completed,
    Interrupted,
    Failed,
}

#[derive(Serialize)]
pub(super) struct ReadyFrame<'a> {
    pub(super) r#type: &'static str,
    pub(super) protocol: &'static str,
    #[serde(serialize_with = "serialize_session")]
    pub(super) session_id: &'a SessionId,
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
pub(super) struct TurnCompleteFrame<'a> {
    pub(super) r#type: &'static str,
    #[serde(serialize_with = "serialize_session")]
    pub(super) session_id: &'a SessionId,
    pub(super) status: TurnStatus,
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

pub(super) fn emit_terminal_error<O: Write, E: Write>(
    output: &mut BoundedOutput<O, E>,
    error: &RunError,
) {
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

pub(super) fn emit_ack<O: Write, E: Write>(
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

pub(super) fn emit_error<O: Write, E: Write>(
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

pub(super) fn spawn_stdin_reader(max_bytes: usize) -> Result<mpsc::Receiver<StdinFrame>, RunError> {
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

fn serialize_session<S: serde::Serializer>(
    session: &SessionId,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    crate::run::outcome::serialize_session(session, serializer)
}
