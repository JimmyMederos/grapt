//! Incremental acquisition for recovery reads. One poll performs bounded,
//! nonblocking I/O; the existing encoder and head parser remain authoritative.

use super::*;

const IO_PER_POLL: usize = 8;

pub(super) struct PendingHttp {
    stream: TcpStream,
    request: Vec<u8>,
    written: usize,
    reply: ReplyReader,
    subscription: bool,
    /// Whether the request is a read that may be sent again: only then may
    /// a failure after sending be reported as transient.
    reissuable: bool,
    reads: usize,
    pub(super) allowance: crate::allowance::Allowance,
}

impl std::fmt::Debug for PendingHttp {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Encoded request bytes contain the existing Basic header.
        formatter
            .debug_struct("PendingHttp")
            .field("written", &self.written)
            .field("reads", &self.reads)
            .field("subscription", &self.subscription)
            .field("reissuable", &self.reissuable)
            .finish_non_exhaustive()
    }
}

impl PendingHttp {
    pub(super) fn new(
        stream: TcpStream,
        request: Vec<u8>,
        bound: usize,
        subscription: bool,
        method: Method,
    ) -> Result<Self, TransportError> {
        stream
            .set_nonblocking(true)
            .map_err(|error| TransportError::from_io("nonblocking socket", error))?;
        Ok(Self {
            stream,
            request,
            written: 0,
            reply: if subscription {
                ReplyReader::new()
            } else {
                ReplyReader::bounded(bound)
            },
            subscription,
            reissuable: matches!(method, Method::Get),
            reads: 0,
            allowance: crate::allowance::Allowance::within(READ_TIMEOUT),
        })
    }

    /// Spend `allowance` on this request instead of the default.
    pub(super) fn with_allowance(mut self, allowance: crate::allowance::Allowance) -> Self {
        self.allowance = allowance;
        self
    }

    pub(super) fn human_wait(&mut self, waiting: bool) {
        self.allowance.human_wait(waiting);
    }

    /// Carry the decoder across the transition from opening to streaming.
    pub(super) fn into_stream(self) -> (TcpStream, ReplyReader) {
        (self.stream, self.reply)
    }

    pub(super) fn poll(&mut self) -> Result<Option<WireResponse>, TransportError> {
        let polled = self.advance();
        match polled {
            // Once every request byte is written the server may have acted,
            // whatever then fails.
            Err(error) if self.written == self.request.len() => Err(self.after_send(error)),
            polled => polled,
        }
    }

    fn advance(&mut self) -> Result<Option<WireResponse>, TransportError> {
        if self.allowance.expired() {
            return Err(crate::allowance::elapsed());
        }
        for _ in 0..IO_PER_POLL {
            if self.written < self.request.len() {
                match self.stream.write(&self.request[self.written..]) {
                    Ok(0) => {
                        return Err(TransportError::Unavailable {
                            reason: "request socket closed".into(),
                        })
                    }
                    Ok(count) => self.written += count,
                    Err(error) if retry_later(&error) => return Ok(None),
                    Err(error) => return Err(TransportError::from_io("write request", error)),
                }
                continue;
            }
            if (self.subscription || self.reply.ended()) && self.reply.head().is_some() {
                return Ok(self.reply.take_response());
            }
            if self.reads >= MAX_READS {
                return Err(TransportError::Unavailable {
                    reason: "response acquisition read bound reached".into(),
                });
            }
            let mut chunk = [0; 8_192];
            let count = match self.stream.read(&mut chunk) {
                Ok(count) => count,
                Err(error) if retry_later(&error) => return Ok(None),
                Err(error) => return Err(TransportError::from_io("read response", error)),
            };
            self.reads += 1;
            if count == 0 {
                self.reply.close()?;
                return self.reply.take_response().map(Some).ok_or_else(|| {
                    TransportError::Unavailable {
                        reason: "response socket closed before completion".into(),
                    }
                });
            }
            self.reply.push(&chunk[..count])?;
        }
        Ok(None)
    }

    /// What a failure after sending means to the caller. A refusal whose
    /// head arrived is that status, whatever its body; a read may be
    /// reissued, so its truncated body is transient; anything else may have
    /// acted on the server and stays after-send, never to be retried blind.
    fn after_send(&self, error: TransportError) -> TransportError {
        match self.reply.head() {
            Some(head) if !(200..300).contains(&head.status) => TransportError::Status {
                status: head.status,
            },
            _ if self.reissuable => retry_body(error),
            _ => sent(error),
        }
    }
}

/// A request that may have acted on the server: no failure after it was
/// written may read as unsent or as safe to send again.
fn sent(error: TransportError) -> TransportError {
    match error {
        TransportError::Io { reason } | TransportError::Unavailable { reason } => {
            TransportError::AfterSend { reason }
        }
        TransportError::Http(source) => TransportError::AfterSendHttp(source),
        TransportError::UnavailableFraming(source) => TransportError::AfterSendFraming(source),
        other @ (TransportError::Status { .. }
        | TransportError::LocalStatus { .. }
        | TransportError::Contract(_)
        | TransportError::NotConnected
        | TransportError::AfterSend { .. }
        | TransportError::AfterSendHttp(_)
        | TransportError::AfterSendLocal(_)
        | TransportError::AfterSendFraming(_)
        | TransportError::ResponseTooLarge { .. }
        | TransportError::FrameTooLarge { .. }
        | TransportError::NotUtf8 { .. }
        | TransportError::ServerTooOld { .. }) => other,
    }
}

/// Recovery reads can be reissued after a truncated or undecodable body.
fn retry_body(error: TransportError) -> TransportError {
    match error {
        TransportError::AfterSendFraming(source) => TransportError::UnavailableFraming(source),
        TransportError::AfterSend { reason } => TransportError::Unavailable { reason },
        other @ (TransportError::Unavailable { .. }
        | TransportError::UnavailableFraming(_)
        | TransportError::Status { .. }
        | TransportError::LocalStatus { .. }
        | TransportError::Contract(_)
        | TransportError::NotConnected
        | TransportError::Io { .. }
        | TransportError::Http(_)
        | TransportError::AfterSendHttp(_)
        | TransportError::AfterSendLocal(_)
        | TransportError::ResponseTooLarge { .. }
        | TransportError::FrameTooLarge { .. }
        | TransportError::NotUtf8 { .. }
        | TransportError::ServerTooOld { .. }) => other,
    }
}

/// A nonblocking socket with nothing ready, or a call a signal interrupted
/// before it moved a byte: the next poll tries again.
fn retry_later(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
    )
}

#[cfg(test)]
#[path = "pending_tests.rs"]
mod tests;
