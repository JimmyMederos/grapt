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
