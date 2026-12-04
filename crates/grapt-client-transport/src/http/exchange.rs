//! One request on its own socket, carrying exactly the headers its caller
//! names: the request's bytes, and a decoder for its reply.
//!
//! [`HttpConnection`] is a window's connection: it adds the headers a window
//! sends and owns that window's subscription. A command-line caller sends
//! its own (a launch mode, a Session-scoped approver) and does its socket
//! I/O on an async runtime. So this half holds no socket at all. It frames a
//! request the way [`HttpConnection`] does, and turns the bytes the caller
//! read back into a head and a body, with the same head bound and parser.

use super::chunked::Chunked;
use super::*;

/// One loopback endpoint and the credential every request to it carries.
#[derive(Clone)]
pub struct Endpoint {
    address: SocketAddr,
    credential: Option<BasicCredential>,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Endpoint")
            .field("address", &self.address)
            .field("authenticated", &self.credential.is_some())
            .finish()
    }
}

impl Endpoint {
    pub fn new(address: SocketAddr, credential: Option<BasicCredential>) -> Self {
        Self {
            address,
            credential,
        }
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The bytes of `request` as sent to this endpoint at `target`, the
    /// path and query as the caller spells them: its credential, `Accept:
    /// accept`, then `headers`, then its body verbatim.
    pub fn request_bytes(
        &self,
        request: &WireRequest,
        target: &str,
        headers: &[(&str, String)],
        accept: &str,
    ) -> Vec<u8> {
        let mut named: Vec<(&str, String)> = Vec::with_capacity(headers.len() + 3);
        if let Some(credential) = &self.credential {
            named.push(("Authorization", credential.header_value().to_owned()));
        }
        named.push(("Accept", accept.to_owned()));
        named.extend(headers.iter().map(|(name, value)| (*name, value.clone())));
        if request.body().is_some() {
            named.push(("Content-Type", "application/json".to_owned()));
        }
        let mut bytes = frame_head(
            self.address,
            request.operation().method(),
            target,
            &named,
            request.body().map(<[u8]>::len),
        )
        .into_bytes();
        bytes.extend_from_slice(request.body().unwrap_or_default());
        bytes
    }
}

/// What a reply's head said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyHead {
    pub status: u16,
    /// The `Content-Type` as sent, parameters included.
    pub content_type: Option<String>,
}

/// How the rest of a body is delimited.
#[derive(Debug)]
enum Framing {
    /// This many bytes are still to come.
    Length(usize),
    Chunked(Chunked),
    /// The body ends when the server closes the connection.
    Close,
}

/// One reply, decoded from the bytes its socket delivered. Every failure
/// here comes after the request was sent, so the server may have acted.
#[derive(Debug, Default)]
pub struct ReplyReader {
    head: Vec<u8>,
    parsed: Option<ReplyHead>,
    framing: Option<Framing>,
    /// Decoded body bytes not yet taken.
    body: Vec<u8>,
    ended: bool,
}

impl ReplyReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// The head, once it has arrived.
    pub fn head(&self) -> Option<&ReplyHead> {
        self.parsed.as_ref()
    }

    /// Whether the whole body has arrived.
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// The body bytes decoded since the last take, framing removed.
    pub fn take_body(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.body)
    }

    /// Decode bytes the socket delivered.
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        if self.framing.is_some() {
            return self.decode(bytes);
        }
        self.head.extend_from_slice(bytes);
        let Some(at) = find_terminator(&self.head) else {
            if self.head.len() > MAX_HEAD_BYTES {
                return Err(HttpError::HeadTooLarge.into_transport());
            }
            return Ok(());
        };
        if at > MAX_HEAD_BYTES {
            return Err(HttpError::HeadTooLarge.into_transport());
        }
        let head = parse_head(&self.head, at)?;
        if !(100..=999).contains(&head.status) {
            return Err(after_send(&format!(
                "the reply head named no valid status: {}",
                head.status
            )));
        }
        self.head = Vec::new();
        // These statuses carry no body, whatever the head declares.
        let framing = if matches!(head.status, 204 | 304) {
            Framing::Length(0)
        } else if head.chunked {
            Framing::Chunked(Chunked::new())
        } else {
            head.content_length.map_or(Framing::Close, Framing::Length)
        };
        self.ended = matches!(framing, Framing::Length(0));
        self.framing = Some(framing);
        self.parsed = Some(ReplyHead {
            status: head.status,
            content_type: head.content_type,
        });
        self.decode(&head.body_prefix)
    }

    /// The server closed the connection: the end of a close-delimited
    /// body, and a failure anywhere else.
    pub fn close(&mut self) -> Result<(), TransportError> {
        if self.ended {
            return Ok(());
        }
        match self.framing {
            Some(Framing::Close) => {
                self.ended = true;
                Ok(())
            }
            Some(_) => Err(after_send("the reply ended before its declared body")),
            None => Err(after_send("the reply ended before its head")),
        }
    }

    fn decode(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        if self.ended {
            return Ok(());
        }
        match &mut self.framing {
            Some(Framing::Length(left)) => {
                let take = (*left).min(bytes.len());
                self.body.extend_from_slice(&bytes[..take]);
                *left -= take;
                self.ended = *left == 0;
            }
            Some(Framing::Chunked(chunked)) => {
                chunked
                    .push(bytes, &mut self.body)
                    .map_err(|reason| after_send(&reason))?;
                self.ended = chunked.done();
            }
            Some(Framing::Close) => self.body.extend_from_slice(bytes),
            None => {}
        }
        Ok(())
    }
}

fn after_send(reason: &str) -> TransportError {
    TransportError::AfterSend {
        reason: reason.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(parts: &[&[u8]]) -> Result<(ReplyReader, Vec<u8>), TransportError> {
        let mut reader = ReplyReader::new();
        let mut body = Vec::new();
        for part in parts {
            reader.push(part)?;
            body.extend(reader.take_body());
        }
        Ok((reader, body))
    }

    #[test]
    fn a_chunked_stream_split_anywhere_arrives_without_its_framing() -> Result<(), TransportError> {
        let wire: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n6\r\ndata:1\r\n0\r\n\r\n";
        for at in 0..wire.len() {
            let (reader, body) = read(&[&wire[..at], &wire[at..]])?;
            let head = reader.head().cloned();
            assert_eq!(head.map(|head| head.status), Some(200), "split at {at}");
            assert_eq!(body, b"data:1", "split at {at}");
            assert!(reader.ended(), "split at {at}");
        }
        Ok(())
    }

    #[test]
    fn a_reply_short_of_its_declared_length_fails_on_close() -> Result<(), TransportError> {
        let (mut reader, _) = read(&[b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort"])?;
        assert!(!reader.ended());
        assert!(matches!(
            reader.close(),
            Err(TransportError::AfterSend { .. })
        ));
        let (mut reader, body) = read(&[b"HTTP/1.1 200 OK\r\n\r\nuntil close"])?;
        assert_eq!(body, b"until close");
        reader.close()?;
        assert!(reader.ended());
        Ok(())
    }

    #[test]
    fn a_request_carries_only_the_headers_its_caller_names() -> Result<(), String> {
        let address = "127.0.0.1:4321".parse().map_err(|_| "address")?;
        let request = WireRequest::new(crate::contract::Operation::EventSubscribe, None, None)
            .map_err(|error| error.to_string())?;
        let bytes = Endpoint::new(address, None).request_bytes(
            &request,
            &request.target(),
            &[("x-grapt-approver", "ses_a".to_owned())],
            "text/event-stream",
        );
        let sent = String::from_utf8_lossy(&bytes);
        assert!(
            sent.starts_with("GET /api/event HTTP/1.1\r\nHost: 127.0.0.1:4321\r\n"),
            "{sent}"
        );
        assert!(sent.contains("\r\nx-grapt-approver: ses_a\r\n"), "{sent}");
        assert!(
            !sent.contains("Authorization") && !sent.contains("X-Grapt-Approver: *"),
            "{sent}"
        );
        Ok(())
    }
}
