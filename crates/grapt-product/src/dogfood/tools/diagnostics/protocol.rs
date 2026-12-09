//! Bounded JSON-RPC framing and requests for one language-server process.
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use url::Url;

use super::Document;

const MESSAGE_LIMIT: usize = 1024 * 1024;
const INPUT_LIMIT: usize = 4 * MESSAGE_LIMIT;
const OUTPUT_LIMIT: usize = 64 * 1024;
const FRAME_LIMIT: usize = 512;
const SEEN_LIMIT: usize = 256;

pub(super) enum Operation {
    Diagnostics(Vec<Document>),
    Navigation {
        document: Document,
        method: &'static str,
        position: Option<(u64, u64)>,
    },
}

type Frame = (usize, Vec<u8>, OwnedSemaphorePermit);

pub(super) struct Inbox(mpsc::Receiver<Frame>);

pub(super) fn inbox() -> (mpsc::Sender<Frame>, Inbox) {
    let (tx, rx) = mpsc::channel(FRAME_LIMIT);
    (tx, Inbox(rx))
}

pub(super) async fn read_frames(
    stdout: ChildStdout,
    frames: mpsc::Sender<Frame>,
) -> Result<(), ProtocolError> {
    let mut stdout = BufReader::new(stdout);
    let capacity = Arc::new(Semaphore::new(INPUT_LIMIT));
    loop {
        let (bytes, body) = read_frame(&mut stdout).await?;
        // Fail on backlog rather than deadlocking a server that writes while
        // it waits to read a document. Queue raw bytes, not expanded JSON.
        let permit = Arc::clone(&capacity)
            .try_acquire_many_owned(bytes as u32)
            .map_err(|_| ProtocolError::FrameQueueBound)?;
        frames
            .try_send((bytes, body, permit))
            .map_err(|_| ProtocolError::FrameQueueBound)?;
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

pub(super) struct Connection<'a> {
    stdin: ChildStdin,
    incoming: Inbox,
    root: Url,
    folders: Value,
    initialization: &'a Value,
    save_text: bool,
    next_id: i64,
    frames: usize,
    bytes: usize,
    seen: BTreeSet<Url>,
}

impl<'a> Connection<'a> {
    pub(super) fn new(
        stdin: ChildStdin,
        incoming: Inbox,
        root: &Path,
        initialization: &'a Value,
    ) -> Result<Self, ProtocolError> {
        let root = Url::from_directory_path(root).map_err(|_| ProtocolError::InvalidRoot)?;
        let folders = json!([{"uri":root.as_str(),"name":"workspace"}]);
        Ok(Self {
            stdin,
            incoming,
            root,
            folders,
            initialization,
            save_text: false,
            next_id: 3,
            bytes: 0,
            frames: 0,
            seen: BTreeSet::new(),
        })
    }

    pub(super) async fn initialize(&mut self) -> Result<(), ProtocolError> {
        self.send(json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
            "processId":std::process::id(), "rootUri":self.root.as_str(), "workspaceFolders":self.folders,
            "initializationOptions":self.initialization,
            "capabilities":{"workspace":{"configuration":true, "applyEdit":false},
                "textDocument":{"publishDiagnostics":{"versionSupport":true}}}
        }})).await?;
        let result = self.response(1).await?;
        let capabilities = result
            .get("capabilities")
            .filter(|value| value.is_object())
            .ok_or(ProtocolError::CapabilitiesNotObject)?;
        self.save_text =
            capabilities.pointer("/textDocumentSync/save/includeText") == Some(&Value::Bool(true));
        self.notify("initialized", json!({})).await
    }

    pub(super) fn reset_budget(&mut self) {
        self.bytes = 0;
        self.frames = 0;
    }

    pub(super) async fn receive(&mut self) -> Result<Value, ProtocolError> {
        let (bytes, body, _permit) = self
            .incoming
            .0
            .recv()
            .await
            .ok_or(ProtocolError::ReaderClosed)?;
        self.frames += 1;
        self.bytes += bytes;
        if self.frames > FRAME_LIMIT {
            return Err(ProtocolError::FrameCountBound);
        }
        if self.bytes > INPUT_LIMIT {
            return Err(ProtocolError::BodyEmptyOrOverBudget);
        }
        decode(&body)
    }

    pub(super) async fn unsolicited(&mut self, message: &Value) -> Result<(), ProtocolError> {
        if self.serve_request(message).await? || message.get("method").is_some() {
            return Ok(());
        }
        Err(ProtocolError::UnexpectedResponseId)
    }

    pub(super) async fn execute(&mut self, operation: Operation) -> Result<Value, ProtocolError> {
        let result = match operation {
            Operation::Diagnostics(documents) => self.diagnostics(&documents).await?,
            Operation::Navigation {
                document,
                method,
                position,
            } => {
                self.open(&document).await?;
                let mut params = json!({"textDocument":{"uri":document.uri.as_str()}});
                if let Some((line, character)) = position {
                    params["position"] = json!({"line":line,"character":character});
                }
                if method == "textDocument/references" {
                    params["context"] = json!({"includeDeclaration":true});
                }
                let id = self.next_id;
                self.next_id = id.checked_add(1).ok_or(ProtocolError::RequestIdExhausted)?;
                self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
                    .await?;
                let value = self.response(id).await?;
                self.close(&document).await?;
                value
            }
        };
        if serde_json::to_vec(&result)
            .map_err(ProtocolError::Encode)?
            .len()
            > OUTPUT_LIMIT
        {
            return Err(ProtocolError::DiagnosticsOutputBound);
        }
        Ok(result)
    }

    async fn diagnostics(&mut self, documents: &[Document]) -> Result<Value, ProtocolError> {
        let mut first_open = Vec::with_capacity(documents.len());
        for document in documents {
            first_open.push(self.open(document).await?);
            let mut save = json!({"textDocument":{"uri":document.uri.as_str()}});
            if self.save_text {
                save["text"] = json!(&document.text);
            }
            self.notify("textDocument/didSave", save).await?;
        }
        let mut results = vec![None; documents.len()];
        while results.iter().any(Option::is_none) {
            let message = self.receive().await?;
            if message.get("method").and_then(Value::as_str)
                != Some("textDocument/publishDiagnostics")
                || message.get("id").is_some()
            {
                self.unsolicited(&message).await?;
                continue;
            }
            let (uri, version, items) = publication(&message)
                .map_err(|error| ProtocolError::IncompleteExchange(Box::new(error)))?;
            let Some(index) = documents.iter().position(|document| document.uri == uri) else {
                continue;
            };
            let document = &documents[index];
            if results[index].is_some()
                || version.is_some_and(|number| number != document.version.0)
            {
                continue;
            }
            let path = document
                .path
                .to_str()
                .ok_or(ProtocolError::DocumentPathNotUtf8)?;
            results[index] = Some(if version.is_none() && !first_open[index] {
                json!({"path":path,"status":"unavailable","reason":"unversioned diagnostics cannot be matched to this edit on a warm server"})
            } else {
                json!({"path":path,"status":if items.is_empty() {"clean"} else {"reported"},
                    "version":version,"versioned":version.is_some(),"items":items})
            });
        }
        for document in documents {
            self.close(document).await?;
        }
        results
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .map(Value::Array)
            .ok_or(ProtocolError::DiagnosticsMissing)
    }

    async fn open(&mut self, document: &Document) -> Result<bool, ProtocolError> {
        // Open only for the current request. Remember prior opens without
        // retaining worktree text, so stale unversioned feedback is never
        // reported as belonging to a newer edit.
        let first = self.seen.len() < SEEN_LIMIT && self.seen.insert(document.uri.clone());
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument":{
                "uri":document.uri.as_str(), "languageId":document.language,
                "text":document.text, "version":document.version.0
            }}),
        )
        .await?;
        Ok(first)
    }

    async fn close(&mut self, document: &Document) -> Result<(), ProtocolError> {
        self.notify(
            "textDocument/didClose",
            json!({"textDocument":{"uri":document.uri.as_str()}}),
        )
        .await
    }

    async fn response(&mut self, id: i64) -> Result<Value, ProtocolError> {
        loop {
            let message = self.receive().await?;
            if message.get("method").is_none() {
                return response_result(&message, id);
            }
            self.serve_request(&message).await?;
        }
    }

    async fn serve_request(&mut self, message: &Value) -> Result<bool, ProtocolError> {
        if let Some(reply) = request(message, self.initialization, &self.folders)? {
            self.send(reply).await?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn send(&mut self, message: Value) -> Result<(), ProtocolError> {
        send(&mut self.stdin, message).await
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), ProtocolError> {
        self.send(json!({"jsonrpc":"2.0","method":method,"params":params}))
            .await
    }

    pub(super) async fn shutdown(&mut self) -> Result<(), ProtocolError> {
        self.send(json!({"jsonrpc":"2.0","id":2,"method":"shutdown","params":null}))
            .await?;
        if !self.response(2).await?.is_null() {
            return Err(ProtocolError::ShutdownResultNotNull);
        }
        self.send(json!({"jsonrpc":"2.0","method":"exit"})).await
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
            json!({"applied":false, "failureReason":"Grapt LSP observations cannot apply edits"})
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
pub(in crate::dogfood::tools) enum ProtocolError {
    #[error("LSP frame queue exceeded its bounded capacity")]
    FrameQueueBound,
    #[error("LSP reader closed")]
    ReaderClosed,
    #[error("LSP request identity exhausted")]
    RequestIdExhausted,
    #[error("LSP workspace root must be an absolute directory path")]
    InvalidRoot,
    #[error("LSP result exceeds the 64 KiB output limit")]
    DiagnosticsOutputBound,
    #[error("LSP initialize result must contain a capabilities object")]
    CapabilitiesNotObject,
    #[error("LSP shutdown result must be null")]
    ShutdownResultNotNull,
    #[error("LSP diagnostics are missing for an open document")]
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
