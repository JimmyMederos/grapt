//! Incremental acquisition for recovery reads. One poll performs bounded,
//! nonblocking I/O; the existing encoder and head parser remain authoritative.

use super::framing::Framing;
use super::*;

const IO_PER_POLL: usize = 8;

pub(super) struct PendingHttp {
    stream: TcpStream,
    request: Vec<u8>,
    written: usize,
    head: Vec<u8>,
    response: Option<WireResponse>,
    /// The reply's framing, once its head has arrived. A subscription
    /// hands it on with its socket, mid-chunk if need be.
    framing: Option<Framing>,
    bound: usize,
    subscription: bool,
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
            .finish_non_exhaustive()
    }
}

impl PendingHttp {
    pub(super) fn new(
        stream: TcpStream,
        request: Vec<u8>,
        bound: usize,
        subscription: bool,
    ) -> Result<Self, TransportError> {
        stream
            .set_nonblocking(true)
            .map_err(|error| TransportError::from_io("nonblocking socket", error))?;
        Ok(Self {
            stream,
            request,
            written: 0,
            head: Vec::new(),
            response: None,
            framing: None,
            bound,
            subscription,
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

    /// The socket and the rest of its reply's framing, for a subscription
    /// that stays open after its head.
    pub(super) fn into_stream(self) -> (TcpStream, Option<Framing>) {
        (self.stream, self.framing)
    }

    pub(super) fn poll(&mut self) -> Result<Option<WireResponse>, TransportError> {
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
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        return Ok(None)
                    }
                    Err(error) => return Err(TransportError::from_io("write request", error)),
                }
                continue;
            }
            if self.response.is_some()
                && (self.subscription || self.framing.as_ref().is_some_and(Framing::ended))
            {
                return Ok(self.response.take());
            }
            if self.reads >= MAX_READS {
                return Err(TransportError::Unavailable {
                    reason: "response acquisition read bound reached".into(),
                });
            }
            let mut chunk = [0; 8_192];
            let count = match self.stream.read(&mut chunk) {
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
                Err(error) => return Err(TransportError::from_io("read response", error)),
            };
            self.reads += 1;
            if count == 0 {
                let complete = self
                    .framing
                    .as_mut()
                    .is_some_and(|framing| framing.close().is_ok());
                let closed = self.response.take().filter(|_| complete);
                return closed.map(Some).ok_or_else(|| TransportError::Unavailable {
                    reason: "response socket closed before completion".into(),
                });
            }
            if let (Some(response), Some(framing)) = (&mut self.response, &mut self.framing) {
                framing
                    .decode(&chunk[..count], &mut response.body)
                    .map_err(|reason| TransportError::Unavailable { reason })?;
                if response.body.len() > self.bound {
                    return Err(TransportError::ResponseTooLarge { bound: self.bound });
                }
            } else {
                if self.head.len().saturating_add(count) > MAX_HEAD_BYTES + chunk.len() {
                    return Err(HttpError::HeadTooLarge.into_transport());
                }
                self.head.extend_from_slice(&chunk[..count]);
                if let Some(at) = find_terminator(&self.head) {
                    if at > MAX_HEAD_BYTES {
                        return Err(HttpError::HeadTooLarge.into_transport());
                    }
                    let head = parse_head(&self.head, at)?;
                    if !self.subscription
                        && head
                            .content_length
                            .is_some_and(|length| length > self.bound)
                    {
                        return Err(TransportError::ResponseTooLarge { bound: self.bound });
                    }
                    let mut framing = Framing::for_head(&head);
                    let mut body = Vec::new();
                    framing
                        .decode(&head.body_prefix, &mut body)
                        .map_err(|reason| TransportError::Unavailable { reason })?;
                    if body.len() > self.bound {
                        return Err(TransportError::ResponseTooLarge { bound: self.bound });
                    }
                    self.framing = Some(framing);
                    self.response = Some(WireResponse {
                        status: head.status,
                        body,
                    });
                    self.head.clear();
                } else if self.head.len() > MAX_HEAD_BYTES {
                    return Err(HttpError::HeadTooLarge.into_transport());
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
#[path = "pending_tests.rs"]
mod tests;
