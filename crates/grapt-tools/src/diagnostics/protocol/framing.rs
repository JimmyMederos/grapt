//! Bounded LSP wire framing, inbox buffering, and JSON-RPC message validation.
use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use url::Url;

use super::error::ProtocolError;

const MESSAGE_LIMIT: usize = 1024 * 1024;
const INPUT_LIMIT: usize = 4 * MESSAGE_LIMIT;
const FRAME_LIMIT: usize = 512;
const BACKGROUND_WINDOW: Duration = Duration::from_secs(1);

type Frame = (usize, Vec<u8>);
type Inbound = Result<(Frame, OwnedSemaphorePermit), ProtocolError>;

/// Sender half of a bounded LSP stdout frame channel.
pub struct FrameSender(mpsc::Sender<Inbound>);

impl fmt::Debug for FrameSender {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FrameSender")
            .finish_non_exhaustive()
    }
}

/// Bounded receiver and deferral queue for framed LSP messages.
pub struct Inbox {
    incoming: mpsc::Receiver<Inbound>,
    deferred: VecDeque<Result<Frame, ProtocolError>>,
    deferred_budget: Budget,
    background_budget: Budget,
    background_since: Instant,
    pub(super) ended: bool,
}

impl fmt::Debug for Inbox {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Inbox")
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

pub fn inbox() -> (FrameSender, Inbox) {
    let (tx, incoming) = mpsc::channel(FRAME_LIMIT);
    let inbox = Inbox {
        incoming,
        deferred: VecDeque::new(),
        deferred_budget: Budget::ZERO,
        background_budget: Budget::ZERO,
        background_since: Instant::now(),
        ended: false,
    };
    (FrameSender(tx), inbox)
}

impl Inbox {
    pub(super) async fn read(
        &mut self,
        mode: ReceiveMode,
    ) -> Result<(usize, Value), ProtocolError> {
        loop {
            let (bytes, body) = if let Some(frame) = self.deferred.pop_front() {
                let frame = frame?;
                self.deferred_budget.frames -= 1;
                self.deferred_budget.bytes -= frame.0;
                frame
            } else {
                self.read_pipe().await?
            };
            let message = decode(&body)?;
            if !mode.ignores(&message) {
                return Ok((bytes, message));
            }
            self.background(bytes).await;
        }
    }

    pub(super) async fn read_pipe(&mut self) -> Result<Frame, ProtocolError> {
        let (frame, _permit) = self
            .incoming
            .recv()
            .await
            .ok_or(ProtocolError::ReaderClosed)??;
        Ok(frame)
    }

    pub(super) async fn defer(
        &mut self,
        frame: Result<Frame, ProtocolError>,
        mode: ReceiveMode,
    ) -> Result<(), ProtocolError> {
        let frame = frame.and_then(|(bytes, body)| {
            let message = decode(&body)?;
            Ok((bytes, body, message))
        });
        match frame {
            Ok((bytes, _, message)) if mode.ignores(&message) => self.background(bytes).await,
            Ok((bytes, body, _)) => {
                self.deferred_budget.charge(bytes)?;
                self.deferred.push_back(Ok((bytes, body)));
            }
            Err(error) => {
                self.ended = true;
                self.deferred.push_back(Err(error));
            }
        }
        Ok(())
    }

    async fn background(&mut self, bytes: usize) {
        if self.background_since.elapsed() >= BACKGROUND_WINDOW {
            self.background_since = Instant::now();
            self.background_budget = Budget::ZERO;
        }
        if self.background_budget.charge(bytes).is_err() {
            tokio::task::yield_now().await;
        }
    }
}

pub async fn read_frames(stdout: ChildStdout, frames: FrameSender) {
    let mut stdout = BufReader::new(stdout);
    let capacity = Arc::new(Semaphore::new(INPUT_LIMIT));
    loop {
        let (bytes, body) = match read_frame(&mut stdout).await {
            Ok(frame) => frame,
            Err(error) => {
                // EOF and other read failures are ordered after complete frames.
                let _closed = frames.0.send(Err(error)).await;
                return;
            }
        };
        let Ok(permit) = Arc::clone(&capacity).acquire_many_owned(bytes as u32).await else {
            return;
        };
        if frames.0.send(Ok(((bytes, body), permit))).await.is_err() {
            return;
        }
    }
}

pub(super) struct Budget {
    frames: usize,
    bytes: usize,
}

impl Budget {
    pub(super) const ZERO: Self = Self {
        frames: 0,
        bytes: 0,
    };

    pub(super) fn charge(&mut self, bytes: usize) -> Result<(), ProtocolError> {
        self.frames = self.frames.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes);
        if self.frames > FRAME_LIMIT {
            return Err(ProtocolError::FrameCountBound);
        }
        if self.bytes > INPUT_LIMIT {
            return Err(ProtocolError::BodyEmptyOrOverBudget);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum ReceiveMode {
    Idle,
    Control,
    Diagnostics,
}

impl ReceiveMode {
    fn ignores(self, message: &Value) -> bool {
        if message.get("id").is_some() {
            return false;
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return false;
        };
        matches!(self, Self::Idle)
            || matches!(
                method,
                "$/progress" | "window/logMessage" | "telemetry/event" | "window/showMessage"
            )
            || (method == "textDocument/publishDiagnostics" && !matches!(self, Self::Diagnostics))
    }
}

async fn read_frame(
    stdout: &mut BufReader<ChildStdout>,
) -> Result<(usize, Vec<u8>), ProtocolError> {
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        if header.len() == 4096 {
            return Err(ProtocolError::HeaderOrInputBound);
        }
        header.push(stdout.read_u8().await.map_err(ProtocolError::HeaderRead)?);
    }
    let length = content_length(&header)?;
    if length == 0 || length > MESSAGE_LIMIT {
        return Err(ProtocolError::BodyEmptyOrOverBudget);
    }
    let mut body = vec![0; length];
    stdout
        .read_exact(&mut body)
        .await
        .map_err(ProtocolError::BodyRead)?;
    Ok((header.len() + length, body))
}

fn decode(body: &[u8]) -> Result<Value, ProtocolError> {
    let message = serde_json::from_slice(body).map_err(ProtocolError::InvalidJson)?;
    envelope(&message)?;
    Ok(message)
}

pub(super) fn frame(message: Value) -> Result<String, ProtocolError> {
    let body = serde_json::to_string(&message).map_err(ProtocolError::Encode)?;
    if body.len() > MESSAGE_LIMIT {
        return Err(ProtocolError::OutgoingMessageBound);
    }
    Ok(format!("Content-Length: {}\r\n\r\n{body}", body.len()))
}

pub(super) async fn write_frame(stdin: &mut ChildStdin, frame: &str) -> Result<(), ProtocolError> {
    stdin
        .write_all(frame.as_bytes())
        .await
        .map_err(ProtocolError::FrameWrite)?;
    stdin.flush().await.map_err(ProtocolError::InputFlush)
}

fn content_length(header: &[u8]) -> Result<usize, ProtocolError> {
    let header = std::str::from_utf8(header).map_err(ProtocolError::InvalidHeaderUtf8)?;
    let mut length = None;
    for line in header[..header.len() - 4].split("\r\n") {
        let (name, value) = line
            .split_once(':')
            .ok_or(ProtocolError::HeaderWithoutColon)?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
            || !value.is_ascii()
            || value
                .bytes()
                .any(|byte| byte.is_ascii_control() && byte != b'\t')
        {
            return Err(ProtocolError::InvalidHeaderField);
        }
        let value = value.trim();
        if name.eq_ignore_ascii_case("Content-Length") {
            if length.is_some()
                || value.is_empty()
                || !value.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(ProtocolError::DuplicateOrInvalidLength);
            }
            length = Some(
                value
                    .parse::<usize>()
                    .map_err(ProtocolError::InvalidLength)?,
            );
        } else if name.eq_ignore_ascii_case("Content-Type") {
            for parameter in value.split(';').skip(1) {
                let (key, encoding) = parameter
                    .trim()
                    .split_once('=')
                    .ok_or(ProtocolError::ContentTypeParameterWithoutEquals)?;
                if key.trim().eq_ignore_ascii_case("charset")
                    && !encoding.trim().eq_ignore_ascii_case("utf-8")
                    && !encoding.trim().eq_ignore_ascii_case("utf8")
                {
                    return Err(ProtocolError::UnsupportedCharset);
                }
            }
        }
    }
    length.ok_or(ProtocolError::MissingLength)
}

fn envelope(message: &Value) -> Result<(), ProtocolError> {
    let object = message
        .as_object()
        .ok_or(ProtocolError::EnvelopeNotObject)?;
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(ProtocolError::UnsupportedJsonRpcVersion);
    }
    if object
        .get("id")
        .is_some_and(|id| !id.is_string() && id.as_i64().is_none())
    {
        return Err(ProtocolError::InvalidMessageId);
    }
    if let Some(method) = object.get("method") {
        if method.as_str().is_none_or(str::is_empty)
            || object.contains_key("result")
            || object.contains_key("error")
            || object.get("params").is_some_and(|params| {
                !params.is_object() && !params.is_array() && !params.is_null()
            })
        {
            return Err(ProtocolError::InvalidRequestOrNotification);
        }
    } else {
        if !object.contains_key("id")
            || object.contains_key("params")
            || object.contains_key("result") == object.contains_key("error")
        {
            return Err(ProtocolError::InvalidResponse);
        }
        if object.get("error").is_some_and(|error| {
            error.get("code").and_then(Value::as_i64).is_none()
                || error.get("message").and_then(Value::as_str).is_none()
        }) {
            return Err(ProtocolError::InvalidErrorResponse);
        }
    }
    Ok(())
}

pub(super) fn response_result(message: &Value, id: i64) -> Result<Value, ProtocolError> {
    if message.get("id").and_then(Value::as_i64) != Some(id) {
        return Err(ProtocolError::UnexpectedResponseId);
    }
    if let Some(error) = message.get("error") {
        return Err(ProtocolError::RequestFailed {
            id,
            code: error["code"].clone(),
        });
    }
    Ok(message["result"].clone())
}

pub(super) fn request(
    message: &Value,
    initialization: &Value,
    folders: &Value,
) -> Result<Option<Value>, ProtocolError> {
    let (Some(method), Some(id)) = (
        message.get("method").and_then(Value::as_str),
        message.get("id"),
    ) else {
        return Ok(None);
    };
    let result = match method {
        "workspace/configuration" => {
            let items = message
                .pointer("/params/items")
                .and_then(Value::as_array)
                .ok_or(ProtocolError::ConfigurationItemsNotArray)?;
            if items.len() > 32 || items.iter().any(|item| !item.is_object()) {
                return Err(ProtocolError::ConfigurationItemsInvalidOrOverBound);
            }
            Value::Array(vec![initialization.clone(); items.len()])
        }
        "workspace/workspaceFolders" => folders.clone(),
        "window/workDoneProgress/create" => Value::Null,
        "workspace/applyEdit" => {
            json!({"applied":false, "failureReason":"Grapt LSP observations cannot apply edits"})
        }
        _ => {
            return Ok(Some(json!({"jsonrpc":"2.0", "id":id,
            "error":{"code":-32601, "message":"Method not supported"}})))
        }
    };
    Ok(Some(json!({"jsonrpc":"2.0", "id":id, "result":result})))
}

pub(super) fn publication(message: &Value) -> Result<(Url, Option<i32>, &[Value]), ProtocolError> {
    let params = message
        .get("params")
        .ok_or(ProtocolError::DiagnosticsParamsMissing)?;
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or(ProtocolError::DiagnosticsUriNotString)?;
    let uri = Url::parse(uri).map_err(ProtocolError::InvalidDiagnosticsUri)?;
    let version = params
        .get("version")
        .map(|version| {
            version
                .as_i64()
                .and_then(|version| i32::try_from(version).ok())
                .ok_or(ProtocolError::VersionNotI32)
        })
        .transpose()?;
    let items = params
        .get("diagnostics")
        .and_then(Value::as_array)
        .ok_or(ProtocolError::DiagnosticsNotArray)?;
    if items.len() > 128 {
        return Err(ProtocolError::DiagnosticsItemBound);
    }
    for item in items {
        if item.get("message").and_then(Value::as_str).is_none() {
            return Err(ProtocolError::DiagnosticMessageNotString);
        }
        if item.get("severity").is_some_and(|severity| {
            severity
                .as_u64()
                .is_none_or(|severity| !(1..=4).contains(&severity))
        }) {
            return Err(ProtocolError::SeverityOutOfRange);
        }
        let start = position(item.pointer("/range/start"))?;
        let end = position(item.pointer("/range/end"))?;
        if start > end {
            return Err(ProtocolError::ReversedRange);
        }
    }
    Ok((uri, version, items.as_slice()))
}

fn position(value: Option<&Value>) -> Result<(u64, u64), ProtocolError> {
    let value = value.ok_or(ProtocolError::MissingPosition)?;
    let coordinate = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_u64)
            .filter(|value| *value <= i32::MAX as u64)
            .ok_or(ProtocolError::InvalidPosition)
    };
    Ok((coordinate("line")?, coordinate("character")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn malformed_header_keeps_the_utf8_cause() -> Result<(), Box<dyn Error>> {
        let error = content_length(b"\xff\r\n\r\n")
            .err()
            .ok_or("invalid header parsed")?;
        let source = error
            .source()
            .and_then(|source| source.downcast_ref::<std::str::Utf8Error>())
            .ok_or("header UTF-8 cause was lost")?;
        assert_eq!(error.to_string(), format!("invalid LSP header: {source}"));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn malformed_json_on_child_stdout_keeps_the_decode_cause() -> Result<(), Box<dyn Error>> {
        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("printf 'Content-Length: 1\\r\\n\\r\\n{'")
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut reader = BufReader::new(child.stdout.take().ok_or("missing child stdout")?);
        let (_, body) =
            tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(&mut reader))
                .await??;
        let error = decode(&body).err().ok_or("malformed LSP JSON parsed")?;
        assert!(child.wait().await?.success());
        let source = error
            .source()
            .and_then(|source| source.downcast_ref::<serde_json::Error>())
            .ok_or("JSON decode cause was lost")?;
        assert!(source.is_eof());
        assert_eq!(error.to_string(), format!("invalid LSP JSON: {source}"));
        Ok(())
    }
}
