//! Recovery acquisition must preserve bounded, truthful HTTP failures.
use super::*;
use std::{error::Error, net::TcpListener};

fn over_tcp(
    response: &'static [u8],
    consume: impl FnOnce(SocketAddr) -> Result<WireResponse, TransportError>,
) -> Result<WireResponse, TransportError> {
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| TransportError::from_io("fixture", e))?;
    let address = listener
        .local_addr()
        .map_err(|e| TransportError::from_io("fixture", e))?;
    let peer = std::thread::spawn(move || -> Result<(), String> {
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        for _ in 0..100 {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    socket.set_nonblocking(false).map_err(|e| e.to_string())?;
                    socket
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .map_err(|e| e.to_string())?;
                    socket
                        .set_write_timeout(Some(Duration::from_secs(1)))
                        .map_err(|e| e.to_string())?;
                    let mut request = Vec::new();
                    for _ in 0..64 {
                        let mut bytes = [0; 512];
                        let n = socket.read(&mut bytes).map_err(|e| e.to_string())?;
                        if n == 0 {
                            return Err("fixture request closed".into());
                        }
                        request.extend_from_slice(&bytes[..n]);
                        if request.windows(4).any(|w| w == b"\r\n\r\n") {
                            // Split the status/head/body over separate writes; the
                            // incremental parser must settle exactly the declared body.
                            let split = response.len().min(7);
                            socket
                                .write_all(&response[..split])
                                .map_err(|e| e.to_string())?;
                            std::thread::sleep(Duration::from_millis(10));
                            socket
                                .write_all(&response[split..])
                                .map_err(|e| e.to_string())?;
                            return Ok(());
                        }
                    }
                    return Err("fixture request bound".into());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("fixture did not receive a connection".into())
    });
    let result = consume(address);
    match peer.join() {
        Ok(Ok(())) => (),
        Ok(Err(error)) => panic!("response fixture failed: {error}"),
        Err(_) => panic!("response fixture panicked"),
    }
    result
}

fn acquire(response: &'static [u8], bound: usize) -> Result<WireResponse, TransportError> {
    acquire_as(response, bound, Method::Get)
}

fn acquire_as(
    response: &'static [u8],
    bound: usize,
    method: Method,
) -> Result<WireResponse, TransportError> {
    over_tcp(response, |address| {
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(1))
            .map_err(|e| TransportError::from_io("fixture connect", e))?;
        let mut request = PendingHttp::new(
            stream,
            b"GET / HTTP/1.1\r\n\r\n".to_vec(),
            bound,
            false,
            method,
        )?;
        for _ in 0..200 {
            if let Some(response) = request.poll()? {
                return Ok(response);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("response never settled within its fixture bound")
    })
}

#[test]
fn split_head_and_body_settle_without_blocking() -> Result<(), TransportError> {
    let response = acquire(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok", 16)?;
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"ok");
    Ok(())
}

#[test]
fn declared_and_undeclared_oversize_are_refused() {
    assert!(matches!(
        acquire(b"HTTP/1.1 200 OK\r\nContent-Length: 999999\r\n\r\n", 4),
        Err(TransportError::ResponseTooLarge { bound: 4 })
    ));
    assert!(matches!(
        acquire(b"HTTP/1.1 200 OK\r\n\r\n12345", 4),
        Err(TransportError::ResponseTooLarge { bound: 4 })
    ));
}

#[test]
fn truncated_body_is_retryable() {
    let Err(truncated) = acquire(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nx", 8) else {
        panic!("an incomplete body must fail");
    };
    assert!(truncated.is_transient());
    assert!(matches!(
        truncated,
        TransportError::UnavailableFraming(ResponseFramingError::TruncatedBody)
    ));
    assert_eq!(
        truncated.to_string(),
        "transport temporarily unavailable: the reply ended before its declared body"
    );
    assert_eq!(
        truncated.source().and_then(|source| source.downcast_ref()),
        Some(&ResponseFramingError::TruncatedBody)
    );
}

#[test]
fn malformed_status_preserves_its_source_and_diagnostic_through_tcp() {
    let reply = b"not-an-http-status\r\n\r\n";
    let blocking = over_tcp(reply, |address| {
        let credential =
            BasicCredential::new("fixture", "fixture").map_err(HttpError::into_transport)?;
        HttpConnection::attach(address, credential, Bounds::PRODUCTION).exchange(
            Method::Get,
            "/",
            &[],
            None,
            8,
            READ_TIMEOUT,
        )
    });
    for (result, sent, prefix) in [
        (acquire(reply, 8), false, "transport failed"),
        (blocking, true, "no reply after the request was sent"),
    ] {
        let Err(error) = result else {
            panic!("a malformed status must fail");
        };
        assert!(!error.is_transient());
        assert_eq!(error.is_after_send(), sent);
        assert_eq!(
            error.to_string(),
            format!(
                r#"{prefix}: the response head was malformed: no numeric status in "not-an-http-status""#
            )
        );
        assert!(matches!(
            error.source().and_then(|source| source.downcast_ref()),
            Some(HttpError::HeadMalformed { reason }) if reason == r#"no numeric status in "not-an-http-status""#
        ));
    }
}

#[test]
fn malformed_dto_preserves_its_source_and_diagnostic_through_tcp() -> Result<(), TransportError> {
    use grapt_api::wire::DtoCodecError;

    let reply = acquire(
        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\n\r\n{}",
        8,
    )?;
    assert_eq!(reply.status, 400);
    let Err(error) = crate::wire::decode_invalid_request_message(&reply.body) else {
        panic!("a refusal with no tag or message must fail to decode");
    };
    assert_eq!(
        error.to_string(),
        r#"codec refused the payload: Decode(DecodeError { kind: Data, path: "$._tag" })"#
    );
    assert!(matches!(
        error.source().and_then(|source| source.downcast_ref()),
        Some(DtoCodecError::Decode(_))
    ));
    Ok(())
}

#[test]
fn chunk_size_overflow_keeps_its_parse_error_through_tcp() {
    let Err(error) = acquire(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nFFFFFFFFFFFFFFFFFFFFFFFF\r\n",
        8,
    ) else {
        panic!("a chunk size outside the platform range must fail");
    };
    assert!(matches!(
        error,
        TransportError::UnavailableFraming(ResponseFramingError::Chunk(
            ChunkError::SizeOutOfRange(_)
        ))
    ));
    assert_eq!(
        error.to_string(),
        "transport temporarily unavailable: malformed chunked body: a chunk size exceeded this platform's range"
    );
    let parse = error
        .source()
        .and_then(|error| error.downcast_ref::<ResponseFramingError>())
        .and_then(Error::source)
        .and_then(|error| error.downcast_ref::<ChunkError>())
        .and_then(Error::source)
        .and_then(|error| error.downcast_ref::<std::num::ParseIntError>());
    assert!(parse.is_some_and(|error| *error.kind() == std::num::IntErrorKind::PosOverflow));
}

#[test]
fn pending_request_deadline_and_debug_are_bounded_and_redacted() -> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let stream =
        TcpStream::connect_timeout(&address, Duration::from_secs(1)).map_err(|e| e.to_string())?;
    let mut request = PendingHttp::new(
        stream,
        b"Authorization: Basic FIXTURE_SECRET\r\n\r\n".to_vec(),
        8,
        false,
        Method::Get,
    )
    .map_err(|e| e.to_string())?;
    assert!(!format!("{request:?}").contains("FIXTURE_SECRET"));
    request.allowance = crate::allowance::Allowance::within(Duration::ZERO);
    assert!(request.poll().is_err_and(|error| error.is_transient()));
    Ok(())
}

#[test]
fn interim_and_bodyless_heads_settle_as_their_final_reply() -> Result<(), TransportError> {
    let hinted = acquire(crate::http::head_tests::EARLY_HINTS, 16)?;
    assert_eq!((hinted.status, hinted.body.as_slice()), (200, &b"ok"[..]));
    let unmodified = acquire(crate::http::head_tests::NOT_MODIFIED, 16)?;
    assert_eq!((unmodified.status, unmodified.body.len()), (304, 0));
    Ok(())
}

/// After sending, only a read may report a broken reply as transient; a
/// mutation may have acted and keeps its after-send failure. A refusal whose
/// head arrived is that status, whatever its body.
#[test]
fn a_broken_reply_after_sending_is_transient_only_for_a_read() {
    const BROKEN: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n";
    const REFUSED: &[u8] = b"HTTP/1.1 503 Unavailable\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n";
    const EMPTY_CODING: &[u8] =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding:\r\nContent-Length: 2\r\n\r\nok";
    let interim = b"HTTP/1.1 102 Processing\r\n\r\n"
        .repeat(MAX_INTERIM_HEADS + 1)
        .leak();
    for (reply, method, transient) in [
        (BROKEN, Method::Post, false),
        (BROKEN, Method::Get, true),
        (EMPTY_CODING, Method::Post, false),
        (&*interim, Method::Post, false),
    ] {
        let error = acquire_as(reply, 64, method).err();
        assert!(
            error.as_ref().is_some_and(
                |error| error.is_transient() == transient && error.is_after_send() != transient
            ),
            "{method:?}: {error:?}"
        );
    }
    for method in [Method::Get, Method::Post] {
        let error = acquire_as(REFUSED, 64, method).err();
        assert_eq!(
            error,
            Some(TransportError::Status { status: 503 }),
            "{method:?}"
        );
    }
}
