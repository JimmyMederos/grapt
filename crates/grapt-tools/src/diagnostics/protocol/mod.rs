//! Bounded JSON-RPC framing and requests for one language-server process.
mod error;
mod framing;

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::process::ChildStdin;
use tokio::time::Instant;
use url::Url;

use super::Document;
use framing::{frame, publication, request, response_result, write_frame, Budget, ReceiveMode};

pub use error::{ProtocolError, RequestError};
pub use framing::{inbox, read_frames, FrameSender, Inbox};

const OUTPUT_LIMIT: usize = 64 * 1024;
const SEEN_LIMIT: usize = 256;
const ABANDONED_LIMIT: usize = 128;
const UNVERSIONED_GRACE: Duration = Duration::from_millis(40);
const CLOSE_DRAIN: Duration = Duration::from_millis(10);
const CLOSE_RESERVE: Duration = Duration::from_millis(50);
const WRITE_BOUND: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum Operation {
    Diagnostics(Vec<Document>),
    Navigation {
        document: Document,
        method: &'static str,
        position: Option<(u64, u64)>,
    },
}

pub type Reply = Result<Value, RequestError>;

pub struct RequestWait<'a> {
    pub deadline: Instant,
    pub cancelled: Pin<&'a mut (dyn Future<Output = ()> + Send)>,
}

impl fmt::Debug for RequestWait<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RequestWait")
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum PublicationVersion {
    Versioned,
    Unversioned,
}

pub struct Connection<'a> {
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

impl fmt::Debug for Connection<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Connection")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl<'a> Connection<'a> {
    pub fn new(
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

    pub async fn initialize(&mut self) -> Result<(), ProtocolError> {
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

    pub fn reset_budget(&mut self) {
        self.job_budget = Budget::ZERO;
    }

    async fn receive(&mut self, mode: ReceiveMode) -> Result<Value, ProtocolError> {
        let (bytes, message) = self.incoming.read(mode).await?;
        if !matches!(mode, ReceiveMode::Idle) {
            self.job_budget.charge(bytes)?;
        }
        Ok(message)
    }

    pub async fn receive_idle(&mut self) -> Result<Value, ProtocolError> {
        self.receive(ReceiveMode::Idle).await
    }

    pub async fn unsolicited(&mut self, message: &Value) -> Result<(), ProtocolError> {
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

    pub async fn execute(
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

    pub fn take_close_error(&mut self) -> Option<ProtocolError> {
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

    pub async fn shutdown(&mut self) -> Result<(), ProtocolError> {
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
