//! Interim and bodyless reply heads, through each reader of a reply.
use super::*;

/// Early hints ahead of the final reply, which is all the caller asked for.
pub(super) const EARLY_HINTS: &[u8] = b"HTTP/1.1 103 Early Hints\r\nLink: </a.css>; rel=preload\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
/// A bodyless reply whose framing fields describe the representation.
pub(super) const NOT_MODIFIED: &[u8] =
    b"HTTP/1.1 304 Not Modified\r\nContent-Length: 42\r\nTransfer-Encoding: gzip, chunked\r\n\r\n";

fn received(raw: &[u8]) -> Result<(u16, Vec<u8>), TransportError> {
    let response = HttpConnection::receive(&mut &raw[..], 64)?;
    Ok((response.status, response.body))
}

fn replied(raw: &[u8]) -> Result<(u16, Vec<u8>), TransportError> {
    let mut reader = ReplyReader::new();
    reader.push(raw)?;
    reader.close()?;
    let status = reader.head().map_or(0, |head| head.status);
    Ok((status, reader.take_body()))
}

#[test]
fn an_interim_head_gives_way_to_the_final_reply() -> Result<(), TransportError> {
    assert_eq!(received(EARLY_HINTS)?, (200, b"ok".to_vec()));
    assert_eq!(replied(EARLY_HINTS)?, (200, b"ok".to_vec()));
    Ok(())
}

#[test]
fn a_bodyless_reply_ignores_the_framing_it_describes() -> Result<(), TransportError> {
    assert_eq!(received(NOT_MODIFIED)?, (304, Vec::new()));
    assert_eq!(replied(NOT_MODIFIED)?, (304, Vec::new()));
    Ok(())
}

#[test]
fn endless_interim_heads_are_refused_at_their_bound() {
    let interim = b"HTTP/1.1 102 Processing\r\n\r\n";
    let mut raw = interim.repeat(MAX_INTERIM_HEADS);
    raw.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    assert_eq!(replied(&raw).ok(), Some((200, b"ok".to_vec())));
    // One interim head per delivery: the count holds across reads.
    let mut reader = ReplyReader::new();
    let refused = (0..=MAX_INTERIM_HEADS).find_map(|_| reader.push(interim).err());
    assert_eq!(
        refused,
        Some(HttpError::TooManyInterimHeads.into_transport())
    );
}

#[test]
fn an_empty_transfer_encoding_cannot_hand_framing_to_content_length() {
    for head in [
        &b"HTTP/1.1 200 OK\r\nTransfer-Encoding:\r\nContent-Length: 2\r\n\r\nok"[..],
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: ,\r\nContent-Length: 2\r\n\r\nok",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: \t\r\n\r\nok",
    ] {
        let shown = String::from_utf8_lossy(head);
        assert!(
            received(head).is_err() && replied(head).is_err(),
            "{shown:?}"
        );
    }
}

#[test]
fn retry_after_delta_seconds_is_parsed_on_reply_head() -> Result<(), TransportError> {
    let mut reader = ReplyReader::new();
    reader.push(
        b"HTTP/1.1 503 Service Unavailable\r\nRetry-After:  3 \r\nContent-Length: 2\r\n\r\n{}",
    )?;
    reader.close()?;
    let head = reader.head().ok_or_else(|| TransportError::AfterSend {
        reason: "missing head".to_owned(),
    })?;
    assert_eq!(head.status, 503);
    assert_eq!(head.retry_after, Some(std::time::Duration::from_secs(3)));

    for raw in [
        &b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: Wed, 21 Oct 2015 07:28:00 GMT\r\nContent-Length: 0\r\n\r\n"[..],
        b"HTTP/1.1 503 Service Unavailable\r\nRetry-After:\r\nContent-Length: 0\r\n\r\n",
    ] {
        let mut ignored = ReplyReader::new();
        ignored.push(raw)?;
        ignored.close()?;
        assert_eq!(ignored.head().and_then(|h| h.retry_after), None);
    }
    Ok(())
}
