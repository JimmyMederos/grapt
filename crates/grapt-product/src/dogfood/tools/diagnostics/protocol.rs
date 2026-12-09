//! Bounded, side-effect-free LSP diagnostics exchange for one contained server.

use std::path::Path;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot};
use url::Url;

const MESSAGE_LIMIT: usize = 1024 * 1024;
const INPUT_LIMIT: usize = 4 * MESSAGE_LIMIT;
const OUTPUT_LIMIT: usize = 64 * 1024;

pub(super) async fn collect(
    stdin: &mut ChildStdin,
    stdout: ChildStdout,
    root: &Path,
    initialization: &Value,
    documents: &[super::Document],
) -> Result<Vec<Value>, ProtocolError> {
    let root_uri = Url::from_directory_path(root).map_err(|_| ProtocolError::InvalidRoot)?;
    let folders = json!([{"uri": root_uri.as_str(), "name": "workspace"}]);
    let mut reader = Reader {
        stdout: BufReader::new(stdout),
        bytes: 0,
        frames: 0,
    };
    let initialize = json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
        "processId":null, "rootUri":root_uri.as_str(), "workspaceFolders":folders,
        "initializationOptions":initialization,
        "capabilities":{"workspace":{"configuration":true, "applyEdit":false},
            "textDocument":{"publishDiagnostics":{"versionSupport":true}}}
    }});
    let (replies, pending_replies) = mpsc::channel(32);
    let (shutdown_written, shutdown_pending) = oneshot::channel();
    let (results, ()) = tokio::try_join!(
        read_exchange(
            &mut reader,
            replies,
            shutdown_pending,
            initialization,
            &folders,
            documents
        ),
        write_exchange(
            stdin,
            pending_replies,
            shutdown_written,
            initialize,
            documents
        ),
    )?;
    let output = serde_json::to_vec(&results).map_err(ProtocolError::Encode)?;
    if output.len() > OUTPUT_LIMIT {
        return Err(ProtocolError::DiagnosticsOutputBound);
    }
    Ok(results)
}

#[derive(Debug)]
pub(super) enum Outbound {
    Reply(String),
    Initialized { save_text: bool },
    DiagnosticsComplete,
}

async fn write_exchange(
    stdin: &mut ChildStdin,
    mut replies: mpsc::Receiver<Outbound>,
    shutdown_written: oneshot::Sender<()>,
    initialize: Value,
    documents: &[super::Document],
) -> Result<(), ProtocolError> {
    send(stdin, initialize).await?;
    let save_text = loop {
        match replies
            .recv()
            .await
            .ok_or(ProtocolError::EndedBeforeInitialize)?
        {
            Outbound::Reply(reply) => write_frame(stdin, &reply).await?,
            Outbound::Initialized { save_text } => break save_text,
            Outbound::DiagnosticsComplete => {
                return Err(ProtocolError::DiagnosticsBeforeInitialize)
            }
        }
    };
    let notifications = std::iter::once(json!({
        "jsonrpc":"2.0", "method":"initialized", "params":{}
    }))
    .chain(documents.iter().flat_map(|document| {
        let mut params = json!({"textDocument":{"uri":document.uri.as_str()}});
        if save_text {
            params["text"] = Value::String(document.text.clone());
        }
        [
            json!({"jsonrpc":"2.0", "method":"textDocument/didOpen", "params":{
                "textDocument":{"uri":document.uri.as_str(), "languageId":document.language,
                    "version":document.version.0, "text":document.text}
            }}),
            json!({"jsonrpc":"2.0", "method":"textDocument/didSave", "params":params}),
        ]
    }));
    let mut complete = false;
    for notification in notifications {
        loop {
            match replies.try_recv() {
                Ok(Outbound::Reply(reply)) => write_frame(stdin, &reply).await?,
                Ok(Outbound::DiagnosticsComplete) => complete = true,
                Ok(Outbound::Initialized { .. }) => return Err(ProtocolError::DuplicateInitialize),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    return Err(ProtocolError::EndedDuringNotifications);
                }
            }
        }
        // Never interrupt a partially written frame to service another message.
        send(stdin, notification).await?;
    }
    while !complete {
        match replies
            .recv()
            .await
            .ok_or(ProtocolError::EndedBeforeDiagnostics)?
        {
            Outbound::Reply(reply) => write_frame(stdin, &reply).await?,
            Outbound::DiagnosticsComplete => complete = true,
            Outbound::Initialized { .. } => return Err(ProtocolError::DuplicateInitialize),
        }
    }
    send(
        stdin,
        json!({"jsonrpc":"2.0", "id":2, "method":"shutdown", "params":null}),
    )
    .await?;
    shutdown_written
        .send(())
        .map_err(|_| ProtocolError::EndedBeforeShutdown)?;
    while let Some(command) = replies.recv().await {
        let Outbound::Reply(reply) = command else {
            return Err(ProtocolError::LifecycleAfterShutdown);
        };
        write_frame(stdin, &reply).await?;
    }
    send(stdin, json!({"jsonrpc":"2.0", "method":"exit"})).await
}

async fn read_exchange(
    reader: &mut Reader,
    replies: mpsc::Sender<Outbound>,
    shutdown_pending: oneshot::Receiver<()>,
    initialization: &Value,
    folders: &Value,
    documents: &[super::Document],
) -> Result<Vec<Value>, ProtocolError> {
    let mut results = vec![None; documents.len()];
    let mut initialized = false;
    let mut complete = false;
    loop {
        if initialized && !complete && results.iter().all(Option::is_some) {
            replies
                .try_send(Outbound::DiagnosticsComplete)
                .map_err(ProtocolError::ReplyQueue)?;
            complete = true;
        }
        let message = reader
            .read()
            .await
            .map_err(|error| ProtocolError::IncompleteExchange(Box::new(error)))?;
        if let Some(reply) = request(&message, initialization, folders)? {
            replies
                .try_send(Outbound::Reply(frame(reply)?))
                .map_err(ProtocolError::ReplyQueue)?;
            continue;
        }
        if !initialized {
            if message.get("method").is_some() {
                continue;
            }
            let result = response_result(&message, 1)?;
            let capabilities = result
                .get("capabilities")
                .filter(|value| value.is_object())
                .ok_or(ProtocolError::CapabilitiesNotObject)?;
            let save_text = capabilities.pointer("/textDocumentSync/save/includeText")
                == Some(&Value::Bool(true));
            replies
                .try_send(Outbound::Initialized { save_text })
                .map_err(ProtocolError::ReplyQueue)?;
            initialized = true;
            continue;
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            if !complete {
                return Err(ProtocolError::ResponseBeforeDiagnostics);
            }
            if !response_result(&message, 2)?.is_null() {
                return Err(ProtocolError::ShutdownResultNotNull);
            }
            shutdown_pending
                .await
                .map_err(ProtocolError::ShutdownWrite)?;
            return results
                .into_iter()
                .map(|result| result.ok_or(ProtocolError::DiagnosticsMissing))
                .collect();
        };
        if complete || method != "textDocument/publishDiagnostics" {
            continue;
        }
        let (uri, version, items) = publication(&message)?;
        let Some(index) = documents.iter().position(|document| document.uri == uri) else {
            continue;
        };
        if version.is_some_and(|version| version != documents[index].version.0) {
            continue;
        }
        let path = documents[index]
            .path
            .to_str()
            .ok_or(ProtocolError::DocumentPathNotUtf8)?;
        results[index] = Some(json!({
            "path":path, "status":if items.is_empty() { "clean" } else { "reported" },
            "version":version, "versioned":version.is_some(), "items":items
        }));
    }
}

fn frame(message: Value) -> Result<String, ProtocolError> {
    let body = serde_json::to_string(&message).map_err(ProtocolError::Encode)?;
    if body.len() > MESSAGE_LIMIT {
        return Err(ProtocolError::OutgoingMessageBound);
    }
    Ok(format!("Content-Length: {}\r\n\r\n{body}", body.len()))
}

async fn send(stdin: &mut ChildStdin, message: Value) -> Result<(), ProtocolError> {
    write_frame(stdin, &frame(message)?).await
}

async fn write_frame(stdin: &mut ChildStdin, frame: &str) -> Result<(), ProtocolError> {
    stdin
        .write_all(frame.as_bytes())
        .await
        .map_err(ProtocolError::FrameWrite)?;
    stdin.flush().await.map_err(ProtocolError::InputFlush)
}

struct Reader {
    stdout: BufReader<ChildStdout>,
    bytes: usize,
    frames: usize,
}

impl Reader {
    async fn read(&mut self) -> Result<Value, ProtocolError> {
        if self.frames >= 512 {
            return Err(ProtocolError::FrameCountBound);
        }
        self.frames += 1;
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            if header.len() >= 4096 || self.bytes >= INPUT_LIMIT {
                return Err(ProtocolError::HeaderOrInputBound);
            }
            header.push(
                self.stdout
                    .read_u8()
                    .await
                    .map_err(ProtocolError::HeaderRead)?,
            );
            self.bytes += 1;
        }
        let length = content_length(&header)?;
        if length == 0 || length > MESSAGE_LIMIT || self.bytes + length > INPUT_LIMIT {
            return Err(ProtocolError::BodyEmptyOrOverBudget);
        }
        let mut body = vec![0; length];
        self.stdout
            .read_exact(&mut body)
            .await
            .map_err(ProtocolError::BodyRead)?;
        self.bytes += length;
        let message: Value = serde_json::from_slice(&body).map_err(ProtocolError::InvalidJson)?;
        envelope(&message)?;
        if message.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
            && message.get("id").is_none()
        {
            publication(&message)?;
        }
        Ok(message)
    }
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

fn response_result(message: &Value, id: i64) -> Result<Value, ProtocolError> {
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

fn request(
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
        "client/registerCapability" | "window/workDoneProgress/create" => Value::Null,
        "workspace/applyEdit" => {
            json!({"applied":false, "failureReason":"Diagnostics collection cannot apply edits"})
        }
        _ => {
            return Ok(Some(json!({"jsonrpc":"2.0", "id":id,
            "error":{"code":-32601, "message":"Method not supported"}})))
        }
    };
    Ok(Some(json!({"jsonrpc":"2.0", "id":id, "result":result})))
}

fn publication(message: &Value) -> Result<(Url, Option<i32>, &[Value]), ProtocolError> {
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

#[derive(Debug, thiserror::Error)]
pub(super) enum ProtocolError {
    #[error("LSP workspace root must be an absolute directory path")]
    InvalidRoot,
    #[error("LSP diagnostics exceed the 64 KiB output limit")]
    DiagnosticsOutputBound,
    #[error("LSP reader ended before initialization")]
    EndedBeforeInitialize,
    #[error("LSP diagnostics preceded initialization")]
    DiagnosticsBeforeInitialize,
    #[error("duplicate LSP initialization")]
    DuplicateInitialize,
    #[error("LSP reader ended before document notifications completed")]
    EndedDuringNotifications,
    #[error("LSP reader ended before diagnostics completed")]
    EndedBeforeDiagnostics,
    #[error("LSP reader ended before shutdown")]
    EndedBeforeShutdown,
    #[error("unexpected LSP lifecycle notification after shutdown")]
    LifecycleAfterShutdown,
    #[error("LSP initialize result must contain a capabilities object")]
    CapabilitiesNotObject,
    #[error("unexpected LSP response while awaiting diagnostics")]
    ResponseBeforeDiagnostics,
    #[error("LSP shutdown result must be null")]
    ShutdownResultNotNull,
    #[error("missing LSP diagnostics notification")]
    DiagnosticsMissing,
    #[error("LSP document path must be UTF-8")]
    DocumentPathNotUtf8,
    #[error("outgoing LSP message exceeds 1 MiB")]
    OutgoingMessageBound,
    #[error("LSP input exceeds 512 frames")]
    FrameCountBound,
    #[error("LSP header exceeds 4096 bytes or input exceeds 4 MiB")]
    HeaderOrInputBound,
    #[error("LSP body is empty, exceeds 1 MiB, or input exceeds 4 MiB")]
    BodyEmptyOrOverBudget,
    #[error("LSP header field is missing a colon")]
    HeaderWithoutColon,
    #[error("invalid LSP header field")]
    InvalidHeaderField,
    #[error("duplicate or invalid LSP Content-Length")]
    DuplicateOrInvalidLength,
    #[error("invalid LSP Content-Type parameter")]
    ContentTypeParameterWithoutEquals,
    #[error("LSP Content-Type must use UTF-8")]
    UnsupportedCharset,
    #[error("LSP header is missing Content-Length")]
    MissingLength,
    #[error("LSP message must be an object")]
    EnvelopeNotObject,
    #[error("LSP message must use JSON-RPC 2.0")]
    UnsupportedJsonRpcVersion,
    #[error("LSP message ID must be a string or integer")]
    InvalidMessageId,
    #[error("malformed LSP request or notification")]
    InvalidRequestOrNotification,
    #[error("malformed LSP response")]
    InvalidResponse,
    #[error("malformed LSP error response")]
    InvalidErrorResponse,
    #[error("unexpected LSP response ID")]
    UnexpectedResponseId,
    #[error("LSP configuration request must contain an items array")]
    ConfigurationItemsNotArray,
    #[error("LSP configuration request has invalid items or exceeds 32 items")]
    ConfigurationItemsInvalidOrOverBound,
    #[error("LSP diagnostics are missing params")]
    DiagnosticsParamsMissing,
    #[error("LSP diagnostics URI must be a string")]
    DiagnosticsUriNotString,
    #[error("LSP diagnostics version must be an i32 when present")]
    VersionNotI32,
    #[error("LSP diagnostics must be an array")]
    DiagnosticsNotArray,
    #[error("LSP diagnostics exceed 128 items per document")]
    DiagnosticsItemBound,
    #[error("LSP diagnostic message must be a string")]
    DiagnosticMessageNotString,
    #[error("LSP diagnostic severity must be between 1 and 4")]
    SeverityOutOfRange,
    #[error("LSP diagnostic range ends before it starts")]
    ReversedRange,
    #[error("LSP diagnostic range is missing a position")]
    MissingPosition,
    #[error("LSP diagnostic position must contain unsigned 31-bit line and character")]
    InvalidPosition,
    #[error("{0}")]
    Encode(#[source] serde_json::Error),
    #[error("invalid LSP JSON: {0}")]
    InvalidJson(#[source] serde_json::Error),
    #[error("invalid LSP header: {0}")]
    InvalidHeaderUtf8(#[source] std::str::Utf8Error),
    #[error("invalid LSP length: {0}")]
    InvalidLength(#[source] std::num::ParseIntError),
    #[error("invalid LSP diagnostics URI: {0}")]
    InvalidDiagnosticsUri(#[source] url::ParseError),
    #[error("write LSP frame: {0}")]
    FrameWrite(#[source] std::io::Error),
    #[error("flush LSP input: {0}")]
    InputFlush(#[source] std::io::Error),
    #[error("read LSP header: {0}")]
    HeaderRead(#[source] std::io::Error),
    #[error("read LSP body: {0}")]
    BodyRead(#[source] std::io::Error),
    #[error("LSP reply queue unavailable: {0}")]
    ReplyQueue(#[source] mpsc::error::TrySendError<Outbound>),
    #[error("LSP shutdown write did not complete: {0}")]
    ShutdownWrite(#[source] oneshot::error::RecvError),
    #[error("LSP diagnostics exchange is incomplete: {0}")]
    IncompleteExchange(#[source] Box<ProtocolError>),
    #[error("LSP request {id} failed with code {code}")]
    RequestFailed { id: i64, code: Value },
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
        let mut reader = Reader {
            stdout: BufReader::new(child.stdout.take().ok_or("missing child stdout")?),
            bytes: 0,
            frames: 0,
        };
        let error = tokio::time::timeout(std::time::Duration::from_secs(5), reader.read())
            .await?
            .err()
            .ok_or("malformed LSP JSON parsed")?;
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
