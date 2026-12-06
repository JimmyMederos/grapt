//! Versioned, correlation-demultiplexed JSONL transport for one bridge process.
//!
//! Frames are read with a bounded streaming reader that refuses an oversized or
//! unterminated line before its buffer can grow past the frame bound. Replies
//! are delivered only to the exchange that is still waiting for them; an
//! unknown, late, or duplicate reply is transport corruption.

use std::collections::BTreeMap;
use std::sync::mpsc::{SyncSender, TrySendError};

use super::owned::PluginProcess;
use super::*;
use crate::protocol::{HostRequest, Response};

type Reply = Result<Response, PluginError>;

pub(super) struct Channel {
    generation: PluginGenerationId,
    input: Mutex<BridgeInput>,
    state: Mutex<ChannelState>,
    frame_bytes: usize,
    pending_limit: usize,
}

struct ChannelState {
    next: u64,
    pending: BTreeMap<u64, SyncSender<Reply>>,
    closed: Option<String>,
}

impl Channel {
    pub(super) fn new(
        input: BridgeInput,
        generation: PluginGenerationId,
        limits: BridgeLimits,
    ) -> Self {
        Self {
            generation,
            input: Mutex::new(input),
            state: Mutex::new(ChannelState {
                next: 1,
                pending: BTreeMap::new(),
                closed: None,
            }),
            frame_bytes: limits.frame_bytes,
            pending_limit: limits.pending_responses,
        }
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
        let (sender, receiver) = mpsc::sync_channel(1);
        let correlation = {
            let mut state = self.state.lock().map_err(|_| PluginError::Poisoned)?;
            if let Some(reason) = &state.closed {
                return Err(PluginError::Protocol(reason.clone()));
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
        let written = serde_json::to_vec(&request)
            .map_err(|error| PluginError::Protocol(error.to_string()))
            .and_then(|bytes| self.write_frame(bytes, "bridge request"));
        if let Err(error) = written {
            self.forget(correlation);
            return Err(error);
        }
        match receiver.recv_timeout(timeout) {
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
            .and_then(|state| state.closed.clone())
    }

    /// Close the channel and settle every waiting exchange with `reason`.
    pub(super) fn close(&self, reason: &str) {
        let pending = match self.state.lock() {
            Ok(mut state) => {
                if state.closed.is_none() {
                    state.closed = Some(reason.to_owned());
                }
                std::mem::take(&mut state.pending)
            }
            Err(_) => return,
        };
        for (_, waiter) in pending {
            let _ = waiter.try_send(Err(PluginError::Protocol(reason.to_owned())));
        }
    }

    /// Deliver a reply to the one exchange waiting for it.
    fn deliver(&self, response: Response) -> Result<(), String> {
        if response.version != PROTOCOL_VERSION || response.generation != self.generation.value() {
            return Err("bridge reply identity does not match its generation".to_owned());
        }
        let waiter = self
            .state
            .lock()
            .map_err(|_| "plugin bridge channel is poisoned".to_owned())?
            .pending
            .remove(&response.correlation);
        let Some(waiter) = waiter else {
            return Err(format!(
                "bridge reply correlation {} is unknown, late, or duplicated",
                response.correlation
            ));
        };
        let _ = waiter.try_send(Ok(response));
        Ok(())
    }

    pub(super) fn write_host_response(
        &self,
        correlation: u64,
        outcome: Result<Value, String>,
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
                error: Some(error.chars().take(4096).collect()),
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
        if bytes.len().saturating_add(1) > self.frame_bytes {
            return self.write_host_response(
                correlation,
                Err("plugin host response exceeds the frame bound".to_owned()),
            );
        }
        self.write_frame(bytes, "plugin host response")
    }

    fn write_frame(&self, mut bytes: Vec<u8>, label: &str) -> Result<(), PluginError> {
        if bytes.len().saturating_add(1) > self.frame_bytes {
            return Err(PluginError::Protocol(format!(
                "{label} exceeds the frame bound"
            )));
        }
        bytes.push(b'\n');
        self.input
            .lock()
            .map_err(|_| PluginError::Poisoned)?
            .write(&bytes)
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
) -> Result<Line, String> {
    line.clear();
    let mut stray = false;
    loop {
        let available = reader.fill_buf().map_err(|error| error.to_string())?;
        if available.is_empty() {
            return if !stray && !line.is_empty() && line.starts_with(prefix) {
                Err("plugin bridge closed its output inside a frame".to_owned())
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
                    "bridge frame exceeds the frame bound".to_owned()
                } else {
                    "bridge frame exceeds the frame bound before its terminator".to_owned()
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

pub(super) struct HostQueues {
    general: SyncSender<HostRequest>,
    events: SyncSender<HostRequest>,
}

impl HostQueues {
    pub(super) fn start(process: &Arc<PluginProcess>, workers: usize) -> Result<Self, PluginError> {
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
pub(super) fn read_bridge_output<R: Read>(output: R, process: Arc<PluginProcess>) {
    let mut reader = BufReader::new(output);
    let mut line = Vec::new();
    let prefix = match read_line(&mut reader, process.frame_bytes(), b"", &mut line) {
        Ok(Line::Frame) => match crate::protocol::BridgeHello::frame_prefix(&line) {
            Ok(prefix) => prefix,
            Err(reason) => {
                process.corrupt(reason);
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
            Ok(Line::Frame) => serde_json::from_slice::<BridgeFrame>(&line)
                .map_err(|error| format!("bridge frame is malformed: {error}")),
            Err(error) => {
                process.settle_stream_end(Some(error));
                return;
            }
        };
        let violation = match frame {
            Ok(BridgeFrame::Response(response)) => process.channel().deliver(response).err(),
            Ok(BridgeFrame::HostRequest(request)) => process.accept_host_request(request).err(),
            Err(error) => Some(error),
        };
        if let Some(reason) = violation {
            process.corrupt(reason);
            return;
        }
    }
}

impl PluginProcess {
    fn accept_host_request(&self, request: HostRequest) -> Result<(), String> {
        if request.kind != HostFrameKind::HostRequest
            || request.version != PROTOCOL_VERSION
            || request.generation != self.generation().value()
        {
            return Err("plugin host request identity does not match the generation".to_owned());
        }
        let refused = match self.host_queues() {
            Some(queues) => queues.submit(request).err(),
            None => Some(request),
        };
        if let Some(request) = refused {
            self.channel()
                .write_host_response(
                    request.correlation,
                    Err("plugin host request queue bound is exhausted".to_owned()),
                )
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod line_tests {
    use super::{read_line, Line};

    fn lines(input: &[u8], limit: usize, prefix: &[u8]) -> Vec<Result<(Line, Vec<u8>), String>> {
        let mut reader = std::io::BufReader::with_capacity(4, input);
        let mut line = Vec::new();
        let mut seen = Vec::new();
        loop {
            match read_line(&mut reader, limit, prefix, &mut line) {
                Ok(Line::End) => return seen,
                Ok(kind) => seen.push(Ok((kind, line.clone()))),
                Err(error) => {
                    seen.push(Err(error));
                    return seen;
                }
            }
        }
    }

    #[test]
    fn stray_output_is_discarded_and_prefixed_frames_survive() {
        let mut stream = b"guest junk without newline\nKEY {\"a\":1}\nKE\nKEY{}\n".to_vec();
        stream.extend_from_slice(&[b'x'; 200]);
        stream.extend_from_slice(b"\nKEY {}\n");
        let seen = lines(&stream, 32, b"KEY ");
        let frames: Vec<Vec<u8>> = seen
            .iter()
            .filter_map(|item| match item {
                Ok((Line::Frame, bytes)) => Some(bytes.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(frames, [b"{\"a\":1}".to_vec(), b"{}".to_vec()]);
        assert!(seen.iter().all(Result::is_ok), "{seen:?}");
    }

    #[test]
    fn oversized_or_truncated_prefixed_frames_still_fail() {
        let long = [b"KEY ".as_slice(), &[b'x'; 64], b"\n"].concat();
        assert!(matches!(lines(&long, 32, b"KEY ").last(), Some(Err(_))));
        assert!(matches!(lines(b"KEY {", 32, b"KEY ").last(), Some(Err(_))));
        assert!(lines(b"stray tail", 32, b"KEY ").is_empty());
    }
}
