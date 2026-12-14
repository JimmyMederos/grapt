//! Versioned, correlation-demultiplexed JSONL transport for one bridge process.
//!
//! Frames are read with a bounded streaming reader that refuses an oversized or
//! unterminated line before its buffer can grow past the frame bound. Replies
//! are delivered only to the exchange that is still waiting for them; an
//! unknown, late, or duplicate reply is transport corruption.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{SyncSender, TrySendError};

use super::*;
use crate::error::BridgeError;
use crate::protocol::{HostRequest, Response};

#[derive(Debug, thiserror::Error)]
pub(super) enum HostRequestError {
    #[error("{0}")]
    Network(#[source] crate::error::NetworkError),
    #[error("{0}")]
    Context(#[source] BridgeError),
    #[error("{0}")]
    Operation(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("plugin host request queue bound is exhausted")]
    QueueBound,
    #[error("plugin host response exceeds the frame bound")]
    ResponseBound,
}

type Reply = Result<Response, PluginError>;
const WRITE_BUDGET: Duration = Duration::from_secs(5);

struct WriteFrame {
    bytes: Vec<u8>,
    deadline: tokio::time::Instant,
    result: SyncSender<Result<(), PluginError>>,
}

pub(super) struct Channel {
    generation: PluginGenerationId,
    input: Mutex<Option<SyncSender<WriteFrame>>>,
    input_closed: Arc<AtomicBool>,
    state: Mutex<ChannelState>,
    frame_bytes: usize,
    pending_limit: usize,
}

/// Why a channel closed: the exact reason every consumer renders, plus
/// the typed bridge violation when the closure carried one, so callers
/// walk `source()` to the violation's real cause.
#[derive(Clone)]
pub(super) enum Closure {
    Reason(String),
    /// The typed violation, shared by every exchange the closure settles;
    /// `BridgeError` is not `Clone` (it carries `io::Error` and decoder
    /// errors), so the share is an `Arc`.
    Violation(Arc<BridgeError>),
}

impl Closure {
    /// The error every waiting and later exchange receives.
    fn error(&self) -> PluginError {
        match self {
            Self::Reason(reason) => PluginError::Protocol(reason.clone()),
            Self::Violation(violation) => PluginError::ProtocolViolation(Arc::clone(violation)),
        }
    }

    /// The exact reason text; both closures render the same text their
    /// original string seam produced.
    fn reason(&self) -> String {
        match self {
            Self::Reason(reason) => reason.clone(),
            Self::Violation(violation) => violation.to_string(),
        }
    }
}

struct ChannelState {
    next: u64,
    pending: BTreeMap<u64, SyncSender<Reply>>,
    closed: Option<Closure>,
}

impl Channel {
    pub(super) fn new(
        mut input: BridgeInput,
        generation: PluginGenerationId,
        limits: BridgeLimits,
    ) -> Result<Self, PluginError> {
        let (sender, receiver) =
            mpsc::sync_channel::<WriteFrame>(limits.pending_responses.clamp(1, 8));
        let input_closed = Arc::new(AtomicBool::new(false));
        let closed = Arc::clone(&input_closed);
        thread::Builder::new()
            .name("plugin-bridge-writer".to_owned())
            .spawn(move || {
                while let Ok(frame) = receiver.recv() {
                    if closed.load(Ordering::Acquire) {
                        break;
                    }
                    if tokio::time::Instant::now() >= frame.deadline {
                        let _ = frame
                            .result
                            .try_send(Err(PluginError::Timeout("bridge input")));
                        break;
                    }
                    let result = input.write(&frame.bytes);
                    let failed = result.is_err();
                    let _ = frame.result.try_send(result);
                    if failed {
                        break;
                    }
                }
            })
            .map_err(|error| PluginError::Spawn(error.to_string()))?;
        Ok(Self {
            generation,
            input: Mutex::new(Some(sender)),
            input_closed,
            state: Mutex::new(ChannelState {
                next: 1,
                pending: BTreeMap::new(),
                closed: None,
            }),
            frame_bytes: limits.frame_bytes,
            pending_limit: limits.pending_responses,
        })
    }

    /// Send one request and wait for its own reply. A timeout leaves the
    /// correlation state untrustworthy; the caller must invalidate the owner.
    pub(super) fn exchange(
        &self,
        operation: &'static str,
        payload: Value,
        timeout: Duration,
        stage: &'static str,
    ) -> Result<Value, PluginError> {
        let deadline = tokio::time::Instant::now()
            .checked_add(timeout)
            .ok_or(PluginError::Timeout(stage))?;
        let (sender, receiver) = mpsc::sync_channel(1);
        let correlation = {
            let mut state = self.state.lock().map_err(|_| PluginError::Poisoned)?;
            if let Some(closure) = &state.closed {
                return Err(closure.error());
            }
            if state.pending.len() >= self.pending_limit {
                return Err(PluginError::Protocol(format!(
                    "plugin bridge pending-response bound of {} is exhausted",
                    self.pending_limit
                )));
            }
            let correlation = state.next;
            state.next = correlation.checked_add(1).ok_or_else(|| {
                PluginError::Protocol("correlation identity overflowed".to_owned())
            })?;
            state.pending.insert(correlation, sender);
            correlation
        };
        let request = Request {
            version: PROTOCOL_VERSION,
            generation: self.generation.value(),
            correlation,
            operation,
            payload,
        };
        let write_deadline = deadline.min(tokio::time::Instant::now() + WRITE_BUDGET);
        let written = serde_json::to_vec(&request)
            .map_err(|error| PluginError::Protocol(error.to_string()))
            .and_then(|bytes| self.write_frame(bytes, "bridge request", write_deadline, stage));
        if let Err(error) = written {
            self.forget(correlation);
            return Err(error);
        }
        match receiver.recv_timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
        {
            Ok(Ok(response)) => {
                if response.outcome != "ok" {
                    return Err(PluginError::Invocation(
                        response
                            .error
                            .unwrap_or_else(|| "plugin returned no error detail".to_owned()),
                    ));
                }
                Ok(response.payload)
            }
            Ok(Err(error)) => Err(error),
            Err(RecvTimeoutError::Timeout) => {
                self.forget(correlation);
                Err(PluginError::Timeout(stage))
            }
            Err(RecvTimeoutError::Disconnected) => Err(PluginError::Protocol(
                self.closed_reason()
                    .unwrap_or_else(|| "plugin bridge exited before replying".to_owned()),
            )),
        }
    }

    fn forget(&self, correlation: u64) {
        if let Ok(mut state) = self.state.lock() {
            state.pending.remove(&correlation);
        }
    }

    pub(super) fn closed_reason(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.closed.as_ref().map(Closure::reason))
    }

    /// Close the channel and settle every waiting exchange with `reason`.
    pub(super) fn close(&self, reason: &str) {
        self.close_with(Closure::Reason(reason.to_owned()));
    }

    /// Close the channel with the exact closure: every waiting exchange
    /// and every later exchange receives the closure's error, and a typed
    /// violation keeps its real cause on the `source()` walk.
    pub(super) fn close_with(&self, closure: Closure) {
        let pending = match self.state.lock() {
            Ok(mut state) => {
                if state.closed.is_none() {
                    state.closed = Some(closure.clone());
                }
                std::mem::take(&mut state.pending)
            }
            Err(_) => return,
        };
        self.input_closed.store(true, Ordering::Release);
        if let Ok(mut input) = self.input.lock() {
            input.take();
        }
        for (_, waiter) in pending {
            let _ = waiter.try_send(Err(closure.error()));
        }
    }

    /// Deliver a reply to the one exchange waiting for it.
    fn deliver(&self, response: Response) -> Result<(), BridgeError> {
        if response.version != PROTOCOL_VERSION || response.generation != self.generation.value() {
            return Err(BridgeError::ReplyIdentity);
        }
        let waiter = self
            .state
            .lock()
            .map_err(|_| BridgeError::ChannelPoisoned)?
            .pending
            .remove(&response.correlation);
        let Some(waiter) = waiter else {
            return Err(BridgeError::UnknownReplyCorrelation(response.correlation));
        };
        let _ = waiter.try_send(Ok(response));
        Ok(())
    }

    /// Render host failures into the bounded host-response wire diagnostic.
    pub(super) fn write_host_response(
        &self,
        correlation: u64,
        outcome: Result<Value, HostRequestError>,
    ) -> Result<(), PluginError> {
        let payload = match outcome {
            Ok(payload) => HostResponsePayload {
                outcome: "ok",
                payload,
                error: None,
            },
            Err(error) => HostResponsePayload {
                outcome: "error",
                payload: Value::Null,
                error: Some(error.to_string().chars().take(4096).collect()),
            },
        };
        let response = HostResponse {
            version: PROTOCOL_VERSION,
            generation: self.generation.value(),
            correlation,
            operation: "host-response",
            payload,
        };
        let bytes = serde_json::to_vec(&response)
            .map_err(|error| PluginError::Protocol(error.to_string()))?;
        if response.payload.outcome == "ok" && bytes.len().saturating_add(1) > self.frame_bytes {
            return self.write_host_response(correlation, Err(HostRequestError::ResponseBound));
        }
        let stage = "plugin host response";
        let deadline = tokio::time::Instant::now() + WRITE_BUDGET;
        self.write_frame(bytes, stage, deadline, stage)
    }

    fn write_frame(
        &self,
        mut bytes: Vec<u8>,
        label: &str,
        deadline: tokio::time::Instant,
        stage: &'static str,
    ) -> Result<(), PluginError> {
        if bytes.len().saturating_add(1) > self.frame_bytes {
            return Err(PluginError::Protocol(format!(
                "{label} exceeds the frame bound"
            )));
        }
        bytes.push(b'\n');
        let (result, receipt) = mpsc::sync_channel(1);
        self.input
            .lock()
            .map_err(|_| PluginError::Poisoned)?
            .as_ref()
            .ok_or_else(|| PluginError::Protocol("plugin bridge input is closed".into()))?
            .try_send(WriteFrame {
                bytes,
                deadline,
                result,
            })
            .map_err(|error| match error {
                TrySendError::Full(_) => {
                    PluginError::Protocol("plugin bridge write queue is full".into())
                }
                TrySendError::Disconnected(_) => {
                    PluginError::Protocol("plugin bridge writer stopped".into())
                }
            })?;
        receipt
            .recv_timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .map_err(|error| match error {
                RecvTimeoutError::Timeout => PluginError::Timeout(stage),
                RecvTimeoutError::Disconnected => {
                    PluginError::Protocol("plugin bridge write receipt was lost".into())
                }
            })?
    }
}

/// What one line of bridge output turned out to be.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Line {
    /// A complete frame carrying this launch's prefix; `line` holds it without the prefix.
    Frame,
    /// Bytes that did not come from the bridge protocol writer; discarded.
    Stray,
    /// The stream closed between frames.
    End,
}

/// Read one newline-terminated line. A line that starts with `prefix` is a
/// frame and is refused before `line` grows past `limit`; any other line is
/// stray guest output, read through to its terminator and never retained.
pub(super) fn read_line<R: BufRead>(
    reader: &mut R,
    limit: usize,
    prefix: &[u8],
    line: &mut Vec<u8>,
) -> Result<Line, BridgeError> {
    line.clear();
    let mut stray = false;
    loop {
        let available = reader.fill_buf().map_err(BridgeError::Io)?;
        if available.is_empty() {
            return if !stray && !line.is_empty() && line.starts_with(prefix) {
                Err(BridgeError::ClosedInsideFrame)
            } else {
                Ok(Line::End)
            };
        }
        let (length, terminated) = match available.iter().position(|byte| *byte == b'\n') {
            Some(index) => (index, true),
            None => (available.len(), false),
        };
        if !stray {
            let room = limit.saturating_add(1).saturating_sub(line.len());
            line.extend_from_slice(&available[..length.min(room)]);
            let possible = if line.len() < prefix.len() {
                prefix.starts_with(line)
            } else {
                line.starts_with(prefix)
            };
            if !possible {
                stray = true;
                line.clear();
            } else if line.len().saturating_add(1) > limit {
                return Err(if terminated {
                    BridgeError::FrameBound
                } else {
                    BridgeError::FrameBoundBeforeTerminator
                });
            }
        }
        reader.consume(length + usize::from(terminated));
        if terminated {
            if stray || line.len() < prefix.len() || (prefix.is_empty() && line.is_empty()) {
                return Ok(Line::Stray);
            }
            line.drain(..prefix.len());
            return Ok(Line::Frame);
        }
    }
}

/// What the transport needs from the bridge process it serves: its frame
/// bound and identity, where host requests go, and how a broken or ended
/// stream settles that process alone.
pub(super) trait BridgeEndpoint: Send + Sync + 'static {
    fn generation(&self) -> PluginGenerationId;
    fn channel(&self) -> &Channel;
    fn frame_bytes(&self) -> usize;
    fn host_queues(&self) -> Option<&HostQueues>;
    /// Answer one admitted host request on this process's channel.
    fn serve_host_request(&self, request: HostRequest);
    /// Corrupt this process with a typed bridge violation.
    fn corrupt_violation(&self, violation: BridgeError);
    /// Settle every pending exchange when the bridge output stream ends.
    fn settle_stream_end(&self, stream_error: Option<BridgeError>);
}

pub(super) struct HostQueues {
    general: SyncSender<HostRequest>,
    events: SyncSender<HostRequest>,
}

impl HostQueues {
    pub(super) fn start<P: BridgeEndpoint>(
        process: &Arc<P>,
        workers: usize,
    ) -> Result<Self, PluginError> {
        let (general, general_requests) = mpsc::sync_channel(workers);
        let (events, event_requests) = mpsc::sync_channel(workers);
        let general_requests = Arc::new(Mutex::new(general_requests));
        for worker in 0..workers {
            let requests = Arc::clone(&general_requests);
            let process = Arc::downgrade(process);
            thread::Builder::new()
                .name(format!("plugin-host-{worker}"))
                .spawn(move || loop {
                    let request = match requests.lock() {
                        Ok(requests) => requests.recv(),
                        Err(_) => return,
                    };
                    let Ok(request) = request else {
                        return;
                    };
                    let Some(process) = process.upgrade() else {
                        return;
                    };
                    process.serve_host_request(request);
                })
                .map_err(|error| PluginError::Spawn(error.to_string()))?;
        }
        let process = Arc::downgrade(process);
        thread::Builder::new()
            .name("plugin-host-events".to_owned())
            .spawn(move || {
                while let Ok(request) = event_requests.recv() {
                    let Some(process) = process.upgrade() else {
                        return;
                    };
                    process.serve_host_request(request);
                }
            })
            .map_err(|error| PluginError::Spawn(error.to_string()))?;
        Ok(Self { general, events })
    }

    fn submit(&self, request: HostRequest) -> Result<(), HostRequest> {
        let waits_for_event = request.operation == HostOperation::EventSubscribe
            && request.payload.get("action").and_then(Value::as_str) == Some("next");
        let queue = if waits_for_event {
            &self.events
        } else {
            &self.general
        };
        queue.try_send(request).map_err(|error| match error {
            TrySendError::Full(request) | TrySendError::Disconnected(request) => request,
        })
    }
}

/// Own one bridge output stream until it closes or corrupts the transport.
/// The first line names the channel prefix; only prefixed lines are frames.
pub(super) fn read_bridge_output<R: Read>(output: R, process: &impl BridgeEndpoint) {
    let mut reader = BufReader::new(output);
    let mut line = Vec::new();
    let prefix = match read_line(&mut reader, process.frame_bytes(), b"", &mut line) {
        Ok(Line::Frame) => match crate::protocol::BridgeHello::frame_prefix(&line) {
            Ok(prefix) => prefix,
            Err(error) => {
                process.corrupt_violation(error);
                return;
            }
        },
        Ok(Line::Stray | Line::End) => {
            process.settle_stream_end(None);
            return;
        }
        Err(error) => {
            process.settle_stream_end(Some(error));
            return;
        }
    };
    loop {
        let frame = match read_line(&mut reader, process.frame_bytes(), &prefix, &mut line) {
            Ok(Line::End) => {
                process.settle_stream_end(None);
                return;
            }
            Ok(Line::Stray) => continue,
            Ok(Line::Frame) => {
                serde_json::from_slice::<BridgeFrame>(&line).map_err(BridgeError::FrameMalformed)
            }
            Err(error) => {
                process.settle_stream_end(Some(error));
                return;
            }
        };
        let violation = match frame {
            Ok(BridgeFrame::Response(response)) => process.channel().deliver(response).err(),
            Ok(BridgeFrame::HostRequest(request)) => accept_host_request(process, request).err(),
            Err(error) => Some(error),
        };
        if let Some(violation) = violation {
            process.corrupt_violation(violation);
            return;
        }
    }
}

fn accept_host_request(
    process: &impl BridgeEndpoint,
    request: HostRequest,
) -> Result<(), BridgeError> {
    if request.kind != HostFrameKind::HostRequest
        || request.version != PROTOCOL_VERSION
        || request.generation != process.generation().value()
    {
        return Err(BridgeError::HostRequestIdentity);
    }
    let refused = match process.host_queues() {
        Some(queues) => queues.submit(request).err(),
        None => Some(request),
    };
    if let Some(request) = refused {
        process
            .channel()
            .write_host_response(request.correlation, Err(HostRequestError::QueueBound))
            .map_err(|error| BridgeError::HostResponse(Box::new(error)))?;
    }
    Ok(())
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn a_bridge_that_stops_reading_stdin_times_out_while_the_child_is_still_live(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut child = Command::new("sh")
            .args(["-c", "exec sleep 10"])
            .stdin(Stdio::piped())
            .spawn()?;
        let result = (|| {
            let input = child.stdin.take().ok_or("child stdin is absent")?;
            let generation = PluginGenerationId::new(1).ok_or("invalid plugin generation")?;
            let channel = Channel::new(
                BridgeInput::Direct(input),
                generation,
                crate::protocol::DEFAULT_BRIDGE_LIMITS,
            )?;
            let reply = channel.exchange(
                "fixture",
                serde_json::Value::String("x".repeat(768 * 1024)),
                Duration::from_millis(200),
                "fixture exchange",
            );
            if !matches!(reply, Err(PluginError::Timeout("fixture exchange")))
                || child.try_wait()?.is_some()
            {
                return Err(format!(
                    "expected a write timeout with the child still live, got {reply:?}"
                )
                .into());
            }
            Ok::<_, Box<dyn std::error::Error>>(())
        })();
        let _ = child.kill();
        child.wait()?;
        result
    }
}
