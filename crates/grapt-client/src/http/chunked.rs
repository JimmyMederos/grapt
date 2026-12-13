//! `Transfer-Encoding: chunked` body framing, decoded incrementally.
//!
//! Bytes are pushed as the socket delivers them; what comes out is the body
//! alone. A size line or trailer longer than its bound is refused rather than
//! buffered, so a peer cannot grow the decoder without sending body bytes.

use super::ChunkError;

/// The longest chunk-size line, extensions included, this decoder reads.
const MAX_LINE_BYTES: usize = 1_024;
/// The most trailer fields read after the last chunk. Each line is already
/// bounded; this bounds how many, so a trailer cannot run forever.
const MAX_TRAILER_LINES: usize = 64;

#[derive(Debug)]
enum State {
    /// Reading a chunk-size line.
    Size,
    /// Inside a chunk, with this many data bytes still to come.
    Data(usize),
    /// After a chunk's data: its CRLF is still to come.
    DataEnd,
    /// After the last chunk: trailer lines until an empty one.
    Trailer,
    Done,
}

#[derive(Debug)]
pub(super) struct Chunked {
    state: State,
    line: Vec<u8>,
    /// Trailer fields read so far.
    trailers: usize,
}

impl Chunked {
    pub(super) fn new() -> Self {
        Self {
            state: State::Size,
            line: Vec::new(),
            trailers: 0,
        }
    }

    /// Whether the terminating chunk and its trailer have arrived.
    pub(super) fn done(&self) -> bool {
        matches!(self.state, State::Done)
    }

    /// Decode `input`, appending body bytes to `body`. Bytes after the end
    /// of the body are ignored: the connection closes after one response.
    pub(super) fn push(&mut self, input: &[u8], body: &mut Vec<u8>) -> Result<(), ChunkError> {
        let mut rest = input;
        while !rest.is_empty() {
            match self.state {
                State::Data(left) => {
                    let take = left.min(rest.len());
                    body.extend_from_slice(&rest[..take]);
                    rest = &rest[take..];
                    self.state = if take == left {
                        State::DataEnd
                    } else {
                        State::Data(left - take)
                    };
                }
                State::Done => return Ok(()),
                State::Size | State::DataEnd | State::Trailer => {
                    let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
                        self.extend_line(rest)?;
                        return Ok(());
                    };
                    self.extend_line(&rest[..end])?;
                    rest = &rest[end + 1..];
                    let line = core::mem::take(&mut self.line);
                    // Every framing line ends in CRLF: a bare LF is framing
                    // another parser may split differently.
                    let line = line.strip_suffix(b"\r").ok_or(ChunkError::BareLineFeed)?;
                    self.state = self.after_line(line)?;
                }
            }
        }
        Ok(())
    }

    fn extend_line(&mut self, bytes: &[u8]) -> Result<(), ChunkError> {
        if self.line.len().saturating_add(bytes.len()) > MAX_LINE_BYTES {
            return Err(ChunkError::LineTooLong);
        }
        self.line.extend_from_slice(bytes);
        Ok(())
    }

    fn after_line(&mut self, line: &[u8]) -> Result<State, ChunkError> {
        match self.state {
            State::Size => {
                // Hex digits only, then optional whitespace before any
                // extension: no sign, no leading or interior space.
                let digits = line.split(|byte| *byte == b';').next().unwrap_or_default();
                let digits = digits
                    .iter()
                    .rposition(|byte| !matches!(byte, b' ' | b'\t'))
                    .map_or(&digits[..0], |last| &digits[..=last]);
                if digits.is_empty() || !digits.iter().all(u8::is_ascii_hexdigit) {
                    return Err(ChunkError::InvalidSize);
                }
                // The ASCII check above also guarantees this borrow is lossless.
                let digits = String::from_utf8_lossy(digits);
                let size =
                    usize::from_str_radix(&digits, 16).map_err(ChunkError::SizeOutOfRange)?;
                Ok(if size == 0 {
                    State::Trailer
                } else {
                    State::Data(size)
                })
            }
            State::DataEnd if line.is_empty() => Ok(State::Size),
            State::DataEnd => Err(ChunkError::SizeMismatch),
            State::Trailer if line.is_empty() => Ok(State::Done),
            State::Trailer => {
                self.trailers += 1;
                if self.trailers > MAX_TRAILER_LINES {
                    return Err(ChunkError::TrailerTooLarge);
                }
                Ok(State::Trailer)
            }
            State::Data(_) | State::Done => Err(ChunkError::OutOfOrder),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(parts: &[&[u8]]) -> Result<(Vec<u8>, bool), ChunkError> {
        let mut decoder = Chunked::new();
        let mut body = Vec::new();
        for part in parts {
            decoder.push(part, &mut body)?;
        }
        Ok((body, decoder.done()))
    }

    #[test]
    fn a_body_split_anywhere_decodes_to_the_same_bytes() -> Result<(), ChunkError> {
        let wire: &[u8] =
            b"5;ext=1\r\nhello\r\n1\r\n \r\na\r\nworld, sse\r\n0\r\nX-Trailer: 1\r\n\r\n";
        let whole = decode(&[wire])?;
        assert_eq!(whole, (b"hello world, sse".to_vec(), true));
        for at in 0..wire.len() {
            assert_eq!(decode(&[&wire[..at], &wire[at..]])?, whole, "split at {at}");
        }
        Ok(())
    }

    #[test]
    fn an_open_stream_yields_each_chunk_before_the_end() -> Result<(), ChunkError> {
        assert_eq!(decode(&[b"3\r\nabc\r\n"])?, (b"abc".to_vec(), false));
        Ok(())
    }

    #[test]
    fn framing_that_is_not_chunked_is_refused() {
        assert!(decode(&[b"zz\r\n"]).is_err());
        assert!(decode(&[b"2\r\nabc\r\n"]).is_err());
        assert!(decode(&[&[b'1'; MAX_LINE_BYTES + 1]]).is_err());
    }

    #[test]
    fn every_framing_line_ends_in_crlf() {
        for wire in [
            &b"5\nhello\r\n0\r\n\r\n"[..],
            b"5\r\nhello\n0\r\n\r\n",
            b"5\r\nhello\r\n0\n\r\n",
            b"5\r\nhello\r\n0\r\nX: 1\n\r\n",
            b"5\r\nhello\r\n0\r\n\n",
        ] {
            assert_eq!(
                decode(&[wire]),
                Err(ChunkError::BareLineFeed),
                "{}",
                String::from_utf8_lossy(wire)
            );
        }
    }

    #[test]
    fn a_trailer_is_bounded_in_fields_as_well_as_line_length() -> Result<(), ChunkError> {
        let field = b"X-T: 1\r\n";
        let mut wire = b"0\r\n".to_vec();
        wire.extend(field.repeat(MAX_TRAILER_LINES));
        wire.extend_from_slice(b"\r\n");
        assert_eq!(decode(&[&wire])?, (Vec::new(), true));
        let mut endless = b"0\r\n".to_vec();
        endless.extend(field.repeat(MAX_TRAILER_LINES + 1));
        assert_eq!(decode(&[&endless]), Err(ChunkError::TrailerTooLarge));
        Ok(())
    }

    #[test]
    fn a_chunk_size_is_bare_hex_digits() -> Result<(), ChunkError> {
        for line in [
            &b"+5\r\n"[..],
            b" 5\r\n",
            b"5 5\r\n",
            b"0x5\r\n",
            b";ext\r\n",
        ] {
            assert!(
                decode(&[line]).is_err(),
                "{}",
                String::from_utf8_lossy(line)
            );
        }
        assert_eq!(
            decode(&[b"5 ;ext\r\nhello\r\n"])?,
            (b"hello".to_vec(), false)
        );
        Ok(())
    }
}
