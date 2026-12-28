use super::syntax::{hex, space, trim_space, Dict, Value};
use super::{PdfError, MAX_DECODED_BYTES};
use flate2::{Decompress, FlushDecompress, Status};
use std::cell::Cell;

pub(super) fn take_budget(
    budget: &Cell<usize>,
    len: usize,
    error: PdfError,
) -> Result<(), PdfError> {
    budget.set(budget.get().checked_sub(len).ok_or(error)?);
    Ok(())
}

pub(super) fn inflate(
    mut raw: &[u8],
    budget: &Cell<usize>,
    mut output: Option<&mut Vec<u8>>,
) -> Result<usize, PdfError> {
    let mut decoder = Decompress::new(true);
    let mut buffer = [0; 8192];
    loop {
        let input_before = decoder.total_in();
        let output_before = decoder.total_out();
        let size = buffer.len().min(budget.get() + 1);
        let status = decoder
            .decompress(raw, &mut buffer[..size], FlushDecompress::None)
            .map_err(PdfError::FlateDecode)?;
        let consumed = (decoder.total_in() - input_before) as usize;
        let produced = (decoder.total_out() - output_before) as usize;
        take_budget(budget, produced, PdfError::StreamBudgetExceeded)?;
        if let Some(bytes) = &mut output {
            bytes.extend_from_slice(&buffer[..produced]);
        }
        raw = &raw[consumed..];
        if status == Status::StreamEnd {
            return Ok(decoder.total_in() as usize);
        }
        if consumed == 0 && produced == 0 {
            return Err(PdfError::Malformed("truncated FlateDecode stream"));
        }
    }
}

pub(super) fn decode(
    dict: &Dict,
    mut bytes: Vec<u8>,
    budget: &Cell<usize>,
) -> Result<Vec<u8>, PdfError> {
    let filters = match dict.get(b"Filter".as_slice()) {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(list)) => list.as_slice(),
        Some(single) => std::slice::from_ref(single),
    };
    if filters.len() > 4 {
        return Err(PdfError::StructureLimit("stream filter chain"));
    }
    if filters.is_empty() {
        take_budget(budget, bytes.len(), PdfError::StreamBudgetExceeded)?;
    }
    for (i, filter) in filters.iter().enumerate() {
        let params = match dict.get(b"DecodeParms".as_slice()) {
            Some(Value::Array(list)) => list.get(i),
            value if i == 0 => value,
            _ => None,
        };
        bytes = match filter.name() {
            Some(b"FlateDecode" | b"Fl") => {
                let mut inflated = Vec::new();
                if inflate(&bytes, budget, Some(&mut inflated))? != bytes.len() {
                    return Err(PdfError::Malformed("extra bytes after FlateDecode stream"));
                }
                match params {
                    None | Some(Value::Null) => inflated,
                    Some(Value::Dict(params)) => predict(inflated, params)?,
                    _ => return Err(PdfError::Unsupported("stream decoding parameters")),
                }
            }
            Some(b"ASCIIHexDecode" | b"AHx") => ascii_hex(&bytes, budget)?,
            Some(b"ASCII85Decode" | b"A85") => ascii85(&bytes, budget)?,
            Some(b"Crypt") if i == 0 && identity(params) => {
                take_budget(budget, bytes.len(), PdfError::StreamBudgetExceeded)?;
                bytes
            }
            _ => return Err(PdfError::Unsupported("stream filter")),
        };
    }
    Ok(bytes)
}

/// Whether Crypt parameters select the Identity filter, which is the default.
fn identity(params: Option<&Value>) -> bool {
    match params {
        None | Some(Value::Null) => true,
        Some(Value::Dict(params)) => params
            .get(b"Name".as_slice())
            .is_none_or(|name| name.name() == Some(b"Identity")),
        Some(_) => false,
    }
}

fn ascii_hex(raw: &[u8], budget: &Cell<usize>) -> Result<Vec<u8>, PdfError> {
    let mut out = Vec::new();
    let mut hi = None;
    for &byte in raw {
        if byte == b'>' {
            if let Some(digit) = hi {
                take_budget(budget, 1, PdfError::StreamBudgetExceeded)?;
                out.push(digit << 4);
            }
            return Ok(out);
        }
        if space(byte) {
            continue;
        }
        let digit = hex(byte)?;
        if let Some(first) = hi.take() {
            take_budget(budget, 1, PdfError::StreamBudgetExceeded)?;
            out.push(first << 4 | digit);
        } else {
            hi = Some(digit);
        }
    }
    Err(PdfError::Malformed("unterminated ASCIIHex stream"))
}

fn ascii85(raw: &[u8], budget: &Cell<usize>) -> Result<Vec<u8>, PdfError> {
    let bytes = trim_space(raw);
    let mut bytes = bytes.strip_prefix(b"<~").unwrap_or(bytes).iter().copied();
    let mut out = Vec::new();
    let mut digits = 0;
    let mut value = 0u64;
    while let Some(byte) = bytes.next() {
        let end = byte == b'~';
        match byte {
            b'z' if digits == 0 => digits = 5,
            b'!'..=b'u' => {
                value = value * 85 + u64::from(byte - b'!');
                digits += 1;
            }
            b'~' if bytes.next() == Some(b'>') && digits != 1 => {
                if digits == 0 {
                    return Ok(out);
                }
                for _ in digits..5 {
                    value = value * 85 + 84;
                }
            }
            _ if space(byte) => continue,
            _ => return Err(PdfError::Malformed("invalid ASCII85 stream")),
        }
        if digits == 5 || end {
            let block =
                u32::try_from(value).map_err(|_| PdfError::Malformed("ASCII85 overflow"))?;
            take_budget(budget, digits - 1, PdfError::StreamBudgetExceeded)?;
            out.extend_from_slice(&block.to_be_bytes()[..digits - 1]);
            if end {
                return Ok(out);
            }
            digits = 0;
            value = 0;
        }
    }
    Err(PdfError::Malformed("unterminated ASCII85 stream"))
}

fn predict(mut data: Vec<u8>, params: &Dict) -> Result<Vec<u8>, PdfError> {
    let field = |key: &[u8]| {
        params
            .get(key)
            .map_or(Some(1), Value::as_uint)
            .ok_or(PdfError::Malformed("invalid predictor parameter"))
    };
    let predictor = field(b"Predictor")?;
    if predictor == 1 {
        return Ok(data);
    }
    let columns = field(b"Columns")?;
    let colors = field(b"Colors")?;
    let bits = if params.contains_key(b"BitsPerComponent".as_slice()) {
        field(b"BitsPerComponent")?
    } else {
        8
    };
    if !(1..=MAX_DECODED_BYTES).contains(&columns)
        || !(1..=32).contains(&colors)
        || !matches!(bits, 1 | 2 | 4 | 8 | 16)
    {
        return Err(PdfError::StructureLimit("predictor dimensions"));
    }
    let samples = columns * colors;
    let width = samples
        .checked_mul(bits)
        .ok_or(PdfError::StructureLimit("predictor row"))?
        .div_ceil(8);
    if width > MAX_DECODED_BYTES {
        return Err(PdfError::StructureLimit("predictor row"));
    }
    if predictor == 2 {
        if !data.len().is_multiple_of(width) {
            return Err(PdfError::Malformed("short TIFF row"));
        }
        for row in data.chunks_exact_mut(width) {
            tiff(row, samples, colors, bits);
        }
        return Ok(data);
    }
    if !(10..=15).contains(&predictor) {
        return Err(PdfError::Unsupported("stream predictor"));
    }
    if !data.len().is_multiple_of(width + 1) {
        return Err(PdfError::Malformed("short PNG row"));
    }
    let step = (colors * bits).div_ceil(8);
    let mut out = Vec::with_capacity(data.len());
    for row in data.chunks_exact(width + 1) {
        for (i, byte) in row[1..].iter().enumerate() {
            let prior = |distance| out.len().checked_sub(distance).map_or(0, |pos| out[pos]);
            let left = if i >= step { prior(step) } else { 0 };
            let up = prior(width);
            let corner = if i >= step { prior(width + step) } else { 0 };
            let delta = match row[0] {
                0 => 0,
                1 => left,
                2 => up,
                3 => ((u16::from(left) + u16::from(up)) / 2) as u8,
                4 => paeth(left, up, corner),
                _ => return Err(PdfError::Malformed("invalid PNG predictor")),
            };
            out.push(byte.wrapping_add(delta));
        }
    }
    Ok(out)
}

fn paeth(left: u8, up: u8, corner: u8) -> u8 {
    let estimate = i16::from(left) + i16::from(up) - i16::from(corner);
    let distance = |sample| (estimate - i16::from(sample)).abs();
    if distance(left) <= distance(up) && distance(left) <= distance(corner) {
        left
    } else if distance(up) <= distance(corner) {
        up
    } else {
        corner
    }
}

// TIFF differencing works on samples, including packed and 16-bit components.
fn tiff(row: &mut [u8], samples: usize, colors: usize, bits: usize) {
    if bits == 16 {
        for i in colors..samples {
            let sample = |p: usize| u16::from_be_bytes([row[2 * p], row[2 * p + 1]]);
            let value = sample(i).wrapping_add(sample(i - colors));
            row[2 * i..2 * i + 2].copy_from_slice(&value.to_be_bytes());
        }
    } else {
        let mask = u8::MAX >> (8 - bits);
        let shift = |i: usize| 8 - bits - (i * bits % 8);
        for i in colors..samples {
            let sample = |p: usize| (row[p * bits / 8] >> shift(p)) & mask;
            let value = sample(i).wrapping_add(sample(i - colors)) & mask;
            let byte = &mut row[i * bits / 8];
            *byte = (*byte & !(mask << shift(i))) | (value << shift(i));
        }
    }
}
