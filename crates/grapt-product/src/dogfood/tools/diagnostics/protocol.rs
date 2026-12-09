//! Bounded JSON-RPC framing and requests for one language-server process.
use std::collections::VecDeque;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use url::Url;

use super::Document;

const MESSAGE_LIMIT: usize = 1024 * 1024;
const INPUT_LIMIT: usize = 4 * MESSAGE_LIMIT;
const OUTPUT_LIMIT: usize = 64 * 1024;
const FRAME_LIMIT: usize = 512;
const SEEN_LIMIT: usize = 256;
const ABANDONED_LIMIT: usize = 128;
const BACKGROUND_WINDOW: Duration = Duration::from_secs(1);
const UNVERSIONED_GRACE: Duration = Duration::from_millis(40);
const CLOSE_DRAIN: Duration = Duration::from_millis(10);
const CLOSE_RESERVE: Duration = Duration::from_millis(50);
const WRITE_BOUND: Duration = Duration::from_secs(2);

pub(super) enum Operation {
    Diagnostics(Vec<Document>),
    Navigation {
        document: Document,
        method: &'static str,
        position: Option<(u64, u64)>,
    },
}

type Frame = (usize, Vec<u8>);
type Inbound = Result<(Frame, OwnedSemaphorePermit), ProtocolError>;
pub(super) type Reply = Result<Value, RequestError>;

pub(super) struct Inbox {
    incoming: mpsc::Receiver<Inbound>,
    deferred: VecDeque<Result<Frame, ProtocolError>>,
    deferred_budget: Budget,
    background_budget: Budget,
    background_since: Instant,
    ended: bool,
}

pub(super) fn inbox() -> (mpsc::Sender<Inbound>, Inbox) {
    let (tx, incoming) = mpsc::channel(FRAME_LIMIT);
    let inbox = Inbox {
        incoming,
        deferred: VecDeque::new(),
        deferred_budget: Budget::ZERO,
        background_budget: Budget::ZERO,
        background_since: Instant::now(),
        ended: false,
    };
    (tx, inbox)
}

impl Inbox {
    async fn read(&mut self, mode: ReceiveMode) -> Result<(usize, Value), ProtocolError> {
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

    async fn read_pipe(&mut self) -> Result<Frame, ProtocolError> {
        let (frame, _permit) = self
            .incoming
            .recv()
            .await
            .ok_or(ProtocolError::ReaderClosed)??;
        Ok(frame)
    }

    async fn defer(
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

pub(super) async fn read_frames(stdout: ChildStdout, frames: mpsc::Sender<Inbound>) {
    let mut stdout = BufReader::new(stdout);
    let capacity = Arc::new(Semaphore::new(INPUT_LIMIT));
    loop {
        let (bytes, body) = match read_frame(&mut stdout).await {
            Ok(frame) => frame,
            Err(error) => {
                // EOF and other read failures are ordered after complete frames.
                let _closed = frames.send(Err(error)).await;
                return;
            }
        };
        let Ok(permit) = Arc::clone(&capacity).acquire_many_owned(bytes as u32).await else {
            return;
        };
        if frames.send(Ok(((bytes, body), permit))).await.is_err() {
            return;
        }
    }
}

struct Budget {
    frames: usize,
    bytes: usize,
}

impl Budget {
    const ZERO: Self = Self {
        frames: 0,
        bytes: 0,
    };

    fn charge(&mut self, bytes: usize) -> Result<(), ProtocolError> {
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
enum ReceiveMode {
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

pub(super) struct RequestWait<'a> {
    pub deadline: Instant,
    pub cancelled: Pin<&'a mut (dyn Future<Output = ()> + Send)>,
}

enum Arrival {
    Message(Value),
    Fallback,
    Interrupted(RequestError),
}

impl RequestWait<'_> {
    async fn interruption(&mut self) -> Option<RequestError> {
        if Instant::now() >= self.deadline {
            return Some(RequestError::TimedOut);
        }
        tokio::select! {
            biased;
            () = self.cancelled.as_mut() => Some(RequestError::Cancelled),
            () = std::future::ready(()) => None,
        }
    }

    async fn receive(
        &mut self,
        connection: &mut Connection<'_>,
        mode: ReceiveMode,
        fallback: Option<Instant>,
    ) -> Result<Arrival, ProtocolError> {
        let cutoff = fallback.map_or(self.deadline, |fallback| self.deadline.min(fallback));
        tokio::select! {
            biased;
            () = self.cancelled.as_mut() => Ok(Arrival::Interrupted(RequestError::Cancelled)),
            result = tokio::time::timeout_at(cutoff, connection.receive(mode)) => match result {
                Ok(message) => message.map(Arrival::Message),
                Err(_) if cutoff < self.deadline => Ok(Arrival::Fallback),
                Err(_) => Ok(Arrival::Interrupted(RequestError::TimedOut)),
            },
        }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum PublicationVersion {
    Versioned,
    Unversioned,
}

pub(super) struct Connection<'a> {
    stdin: ChildStdin,
    incoming: Inbox,
    root: Url,
    folders: Value,
    initialization: &'a Value,
    save_text: bool,
    next_id: i64,
    job_budget: Budget,
    write_mode: ReceiveMode,
    publication_versions: VecDeque<(Url, PublicationVersion)>,
    abandoned: VecDeque<i64>,
    retired_through: i64,
    close_error: Option<ProtocolError>,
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
            job_budget: Budget::ZERO,
            write_mode: ReceiveMode::Control,
            publication_versions: VecDeque::new(),
            abandoned: VecDeque::new(),
            retired_through: 0,
            close_error: None,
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
        self.job_budget = Budget::ZERO;
    }

    async fn receive(&mut self, mode: ReceiveMode) -> Result<Value, ProtocolError> {
        let (bytes, message) = self.incoming.read(mode).await?;
        if !matches!(mode, ReceiveMode::Idle) {
            self.job_budget.charge(bytes)?;
        }
        Ok(message)
    }

    pub(super) async fn receive_idle(&mut self) -> Result<Value, ProtocolError> {
        self.receive(ReceiveMode::Idle).await
    }

    pub(super) async fn unsolicited(&mut self, message: &Value) -> Result<(), ProtocolError> {
        if self.discard_abandoned(message)
            || self.serve_request(message).await?
            || message.get("method").is_some()
        {
            return Ok(());
        }
        Err(ProtocolError::UnexpectedResponseId)
    }

    fn discard_abandoned(&mut self, message: &Value) -> bool {
        if message.get("method").is_some() {
            return false;
        }
        let Some(id) = message.get("id").and_then(Value::as_i64) else {
            return false;
        };
        if (3..=self.retired_through).contains(&id) {
            return true;
        }
        self.abandoned
            .iter()
            .position(|abandoned| *abandoned == id)
            .and_then(|index| self.abandoned.remove(index))
            .is_some()
    }

    async fn abandon(&mut self, id: i64) -> Result<(), ProtocolError> {
        if self.abandoned.len() == ABANDONED_LIMIT {
            // Request IDs increase and only one request is active. A late
            // reply older than the bounded history cannot match an active ID.
            if let Some(retired) = self.abandoned.pop_front() {
                self.retired_through = retired;
            }
        }
        self.abandoned.push_back(id);
        self.notify("$/cancelRequest", json!({"id":id})).await
    }

    pub(super) async fn execute(
        &mut self,
        operation: Operation,
        mut wait: RequestWait<'_>,
    ) -> Result<Reply, ProtocolError> {
        let reply = match operation {
            Operation::Diagnostics(documents) => self.diagnostics(&documents, &mut wait).await?,
            Operation::Navigation {
                document,
                method,
                position,
            } => {
                self.navigation(&document, method, position, &mut wait)
                    .await?
            }
        };
        let Ok(result) = reply else {
            return Ok(reply);
        };
        if serde_json::to_vec(&result)
            .map_err(ProtocolError::Encode)?
            .len()
            > OUTPUT_LIMIT
        {
            return Ok(Err(RequestError::OutputBound));
        }
        Ok(Ok(result))
    }

    async fn navigation(
        &mut self,
        document: &Document,
        method: &str,
        position: Option<(u64, u64)>,
        wait: &mut RequestWait<'_>,
    ) -> Result<Reply, ProtocolError> {
        if let Some(reason) = wait.interruption().await {
            return Ok(Err(reason));
        }
        self.open(document).await?;
        let mut params = json!({"textDocument":{"uri":document.uri.as_str()}});
        if let Some((line, character)) = position {
            params["position"] = json!({"line":line,"character":character});
        }
        if method == "textDocument/references" {
            params["context"] = json!({"includeDeclaration":true});
        }
        if let Some(reason) = wait.interruption().await {
            self.close_completed(std::slice::from_ref(document)).await;
            return Ok(Err(reason));
        }
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(ProtocolError::RequestIdExhausted)?;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        let reply = loop {
            match wait.receive(self, ReceiveMode::Control, None).await? {
                Arrival::Interrupted(reason) => {
                    self.abandon(id).await?;
                    break Err(reason);
                }
                Arrival::Fallback => continue,
                Arrival::Message(message) => {
                    if self.discard_abandoned(&message) {
                        continue;
                    }
                    if message.get("method").is_some() {
                        self.serve_request(&message).await?;
                        continue;
                    }
                    match response_result(&message, id) {
                        Ok(value) => break Ok(value),
                        Err(error @ ProtocolError::RequestFailed { .. }) => {
                            break Err(RequestError::Server(error))
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
        };
        self.close_completed(std::slice::from_ref(document)).await;
        Ok(reply)
    }

    async fn diagnostics(
        &mut self,
        documents: &[Document],
        wait: &mut RequestWait<'_>,
    ) -> Result<Reply, ProtocolError> {
        self.write_mode = ReceiveMode::Diagnostics;
        for (opened, document) in documents.iter().enumerate() {
            if let Some(reason) = wait.interruption().await {
                self.close_completed(&documents[..opened]).await;
                return Ok(Err(reason));
            }
            self.open(document).await?;
            let mut save = json!({"textDocument":{"uri":document.uri.as_str()}});
            if self.save_text {
                save["text"] = json!(&document.text);
            }
            self.notify("textDocument/didSave", save).await?;
        }
        let reply = self.wait_for_diagnostics(documents, wait).await?;
        self.close_completed(documents).await;
        Ok(reply)
    }

    async fn wait_for_diagnostics(
        &mut self,
        documents: &[Document],
        wait: &mut RequestWait<'_>,
    ) -> Result<Reply, ProtocolError> {
        let mut results = vec![None; documents.len()];
        let mut fallback: Vec<Option<(Instant, Value)>> = vec![None; documents.len()];
        while results.iter().any(Option::is_none) {
            let next = fallback.iter().flatten().map(|(at, _)| *at).min();
            match wait.receive(self, ReceiveMode::Diagnostics, next).await? {
                Arrival::Interrupted(reason) => return Ok(Err(reason)),
                Arrival::Fallback => {
                    let now = Instant::now();
                    for ((result, candidate), document) in
                        results.iter_mut().zip(&mut fallback).zip(documents)
                    {
                        if candidate.as_ref().is_some_and(|(at, _)| *at <= now) {
                            *result = candidate.take().map(|(_, value)| value);
                            self.remember_version(
                                document.uri.clone(),
                                PublicationVersion::Unversioned,
                            );
                        }
                    }
                }
                Arrival::Message(message) => {
                    let method = message.get("method").and_then(Value::as_str);
                    if method != Some("textDocument/publishDiagnostics")
                        || message.get("id").is_some()
                    {
                        self.unsolicited(&message).await?;
                        continue;
                    }
                    let (uri, version, items) = publication(&message)
                        .map_err(|error| ProtocolError::IncompleteExchange(Box::new(error)))?;
                    let Some(index) = documents.iter().position(|document| document.uri == uri)
                    else {
                        continue;
                    };
                    let document = &documents[index];
                    if results[index]
                        .as_ref()
                        .is_some_and(|result: &Value| result["versioned"] == true)
                    {
                        continue;
                    }
                    if let Some(version) = version {
                        self.remember_version(uri, PublicationVersion::Versioned);
                        fallback[index] = None;
                        results[index] = if version == document.version.0 {
                            Some(diagnostic_result(document, Some(version), items)?)
                        } else {
                            None
                        };
                    } else if self.publication_version(&uri) != Some(PublicationVersion::Versioned)
                    {
                        let latest = diagnostic_result(document, None, items)?;
                        if results[index].is_some() {
                            results[index] = Some(latest);
                        } else {
                            let at = fallback[index].as_ref().map_or_else(
                                || self.fallback_at(&uri, wait.deadline),
                                |(at, _)| *at,
                            );
                            fallback[index] = Some((at, latest));
                        }
                    }
                }
            }
        }
        let results = results
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or(ProtocolError::DiagnosticsMissing)?;
        Ok(Ok(Value::Array(results)))
    }

    fn publication_version(&self, uri: &Url) -> Option<PublicationVersion> {
        self.publication_versions
            .iter()
            .find_map(|(known, version)| (known == uri).then_some(*version))
    }

    fn remember_version(&mut self, uri: Url, version: PublicationVersion) {
        if let Some(index) = self
            .publication_versions
            .iter()
            .position(|(known, _)| *known == uri)
        {
            self.publication_versions.remove(index);
        } else if self.publication_versions.len() == SEEN_LIMIT {
            self.publication_versions.pop_front();
        }
        self.publication_versions.push_back((uri, version));
    }

    fn fallback_at(&self, uri: &Url, deadline: Instant) -> Instant {
        let now = Instant::now();
        let cutoff = deadline
            .checked_sub(CLOSE_RESERVE)
            .map_or(now, |at| at.max(now));
        // A URI without observed version behavior may still publish the
        // matching version. Keep its candidate until the close reserve.
        if self.publication_version(uri) == Some(PublicationVersion::Unversioned) {
            (now + UNVERSIONED_GRACE).min(cutoff)
        } else {
            cutoff
        }
    }

    async fn open(&mut self, document: &Document) -> Result<(), ProtocolError> {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument":{
                "uri":document.uri.as_str(), "languageId":document.language,
                "text":document.text, "version":document.version.0
            }}),
        )
        .await
    }

    async fn close_completed(&mut self, documents: &[Document]) {
        self.write_mode = ReceiveMode::Idle;
        let result = self.close_documents(documents).await;
        // A complete reply still belongs to the caller if the server exited
        // before taking the document-close notification.
        self.close_error = result.err();
        self.write_mode = ReceiveMode::Control;
    }

    async fn close_documents(&mut self, documents: &[Document]) -> Result<(), ProtocolError> {
        for document in documents {
            self.close(document).await?;
        }
        if documents.iter().any(|document| {
            self.publication_version(&document.uri) != Some(PublicationVersion::Versioned)
        }) {
            // Some unversioned servers clear their diagnostics as they close.
            // Drain those notifications before reopening the URI for another edit.
            if let Ok(result) = tokio::time::timeout(CLOSE_DRAIN, self.drain_close()).await {
                result?;
            }
        }
        Ok(())
    }

    async fn drain_close(&mut self) -> Result<(), ProtocolError> {
        loop {
            let message = self.receive_idle().await?;
            self.unsolicited(&message).await?;
        }
    }

    pub(super) fn take_close_error(&mut self) -> Option<ProtocolError> {
        self.close_error.take()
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
            let message = self.receive(ReceiveMode::Control).await?;
            if self.discard_abandoned(&message) {
                continue;
            }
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
        let encoded = frame(message)?;
        let write = write_frame(&mut self.stdin, &encoded);
        tokio::pin!(write);
        let incoming = &mut self.incoming;
        let mode = self.write_mode;
        // The server may have to finish writing notifications before it can
        // consume this frame. Keep non-background messages in wire order.
        tokio::time::timeout(WRITE_BOUND, async {
            loop {
                tokio::select! {
                    biased;
                    result = &mut write => return result,
                    frame = incoming.read_pipe(), if !incoming.ended => incoming.defer(frame, mode).await?,
                }
            }
        })
        .await
        .map_err(ProtocolError::WriteTimeout)?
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

fn diagnostic_result(
    document: &Document,
    version: Option<i32>,
    items: &[Value],
) -> Result<Value, ProtocolError> {
    let path = document
        .path
        .to_str()
        .ok_or(ProtocolError::DocumentPathNotUtf8)?;
    Ok(
        json!({"path":path,"status":if items.is_empty() {"clean"} else {"reported"},
        "version":version,"versioned":version.is_some(),"items":items}),
    )
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood::tools) enum RequestError {
    #[error("LSP request was cancelled")]
    Cancelled,
    #[error("LSP request timed out")]
    TimedOut,
    #[error("LSP result exceeds the 64 KiB output limit")]
    OutputBound,
    #[error("{0}")]
    Server(#[source] ProtocolError),
}

fn frame(message: Value) -> Result<String, ProtocolError> {
    let body = serde_json::to_string(&message).map_err(ProtocolError::Encode)?;
    if body.len() > MESSAGE_LIMIT {
        return Err(ProtocolError::OutgoingMessageBound);
    }
    Ok(format!("Content-Length: {}\r\n\r\n{body}", body.len()))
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
    #[error("LSP reader closed")]
    ReaderClosed,
    #[error("LSP request identity exhausted")]
    RequestIdExhausted,
    #[error("LSP workspace root must be an absolute directory path")]
    InvalidRoot,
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
    #[error("LSP frame write timed out")]
    WriteTimeout(#[source] tokio::time::error::Elapsed),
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
