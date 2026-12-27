use super::filters::decode;
use super::syntax::{space, trim_space, unsigned, Dict, Lexer, ObjectId, Value};
use super::{PdfError, MAX_PDF_BYTES};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const MAX_XREF_ENTRIES: usize = 65_536;
const MAX_XREF_SECTIONS: usize = 32;

#[derive(Clone, Copy)]
pub(super) enum Entry {
    Free,
    Used { offset: usize, generation: u16 },
    Compressed { stream: u32, index: usize },
}

pub(super) struct Index {
    pub entries: BTreeMap<u32, Entry>,
    pub offsets: BTreeSet<usize>,
    pub root: ObjectId,
    pub encrypt: Option<Value>,
    pub id: Option<Vec<u8>>,
}

struct Sections<'a> {
    bytes: &'a [u8],
    offsets: BTreeSet<usize>,
    streams: BTreeMap<usize, ObjectId>,
    entries_left: usize,
    bytes_left: usize,
    decoded: &'a Cell<usize>,
}

impl Index {
    pub fn read(bytes: &[u8], decoded: &Cell<usize>) -> Result<Self, PdfError> {
        if !bytes.starts_with(b"%PDF-") {
            return Err(PdfError::Malformed("missing PDF header"));
        }
        let mut sections = Sections {
            bytes,
            offsets: BTreeSet::new(),
            streams: BTreeMap::new(),
            entries_left: MAX_XREF_ENTRIES,
            bytes_left: MAX_PDF_BYTES,
            decoded,
        };
        let mut offset = xref_start(bytes)?;
        let mut entries = BTreeMap::new();
        let (mut root, mut encrypt, mut id) = (None, None, None);
        loop {
            let mut revision = BTreeMap::new();
            let mut trailer = sections.read(offset, &mut revision, false)?;
            if let Some(hybrid) = field(&trailer, b"XRefStm")? {
                // Supplemental entries replace free placeholders in this
                // revision only. A newer revision always takes precedence.
                let mut extra = BTreeMap::new();
                let supplement = sections.read(hybrid, &mut extra, true)?;
                for (number, entry) in extra {
                    if matches!(revision.get(&number), None | Some(Entry::Free)) {
                        revision.insert(number, entry);
                    }
                }
                for (key, value) in supplement {
                    if key != b"Prev" {
                        trailer.entry(key).or_insert(value);
                    }
                }
            }
            for (number, entry) in revision {
                entries.entry(number).or_insert(entry);
            }
            if root.is_none() {
                if let Some(value) = trailer.get(b"Root".as_slice()) {
                    root = Some(
                        value
                            .reference()
                            .ok_or(PdfError::Malformed("invalid trailer root"))?,
                    );
                }
            }
            if encrypt.is_none() {
                encrypt = trailer.remove(b"Encrypt".as_slice());
            }
            if id.is_none() {
                if let Some(Value::Array(ids)) = trailer.get(b"ID".as_slice()) {
                    id = ids.first().and_then(Value::bytes).map(Vec::from);
                }
            }
            let Some(prev) = field(&trailer, b"Prev")? else {
                break;
            };
            offset = prev;
        }
        let mut offsets = sections.offsets;
        for (&number, &entry) in &entries {
            if let Entry::Used { offset, generation } = entry {
                if offset >= bytes.len()
                    || (!offsets.insert(offset)
                        && sections.streams.get(&offset) != Some(&ObjectId { number, generation }))
                {
                    return Err(PdfError::Malformed("invalid or shared object offset"));
                }
            }
        }
        Ok(Self {
            entries,
            offsets,
            root: root.ok_or(PdfError::Malformed("missing trailer root"))?,
            encrypt,
            id,
        })
    }
}

fn field(dict: &Dict, key: &[u8]) -> Result<Option<usize>, PdfError> {
    dict.get(key)
        .map(|v| {
            v.as_uint()
                .ok_or(PdfError::Malformed("invalid xref integer"))
        })
        .transpose()
}

impl Sections<'_> {
    fn read(
        &mut self,
        offset: usize,
        entries: &mut BTreeMap<u32, Entry>,
        supplement: bool,
    ) -> Result<Dict, PdfError> {
        if self.offsets.len() >= MAX_XREF_SECTIONS {
            return Err(PdfError::StructureLimit("cross-reference sections"));
        }
        if !self.offsets.insert(offset) {
            return Err(PdfError::Malformed("cyclic cross-reference sections"));
        }
        let section = self
            .bytes
            .get(offset..)
            .ok_or(PdfError::Malformed("xref offset outside file"))?;
        let section = &section[..section.len().min(self.bytes_left)];
        let (trailer, used) = if !supplement && trim_space(section).starts_with(b"xref") {
            read_xref(section, entries, &mut self.entries_left)?
        } else {
            let mut lexer = Lexer::new(section);
            let number = u32::try_from(lexer.uint()?)
                .map_err(|_| PdfError::Malformed("invalid xref object"))?;
            let generation = u16::try_from(lexer.uint()?)
                .map_err(|_| PdfError::Malformed("invalid xref generation"))?;
            lexer.require(b"obj")?;
            let Value::Dict(dict) = lexer.value()? else {
                return Err(PdfError::Malformed("invalid xref stream"));
            };
            if dict.get(b"Type".as_slice()).and_then(Value::name) != Some(b"XRef") {
                return Err(PdfError::Malformed("expected XRef stream"));
            }
            lexer.require(b"stream")?;
            let length =
                field(&dict, b"Length")?.ok_or(PdfError::Malformed("missing xref length"))?;
            let raw = stream_bytes(&mut lexer, length)?;
            let data = decode(&dict, raw.to_vec(), self.decoded)?;
            stream_entries(&dict, &data, entries, &mut self.entries_left)?;
            self.streams.insert(offset, ObjectId { number, generation });
            (dict, section.len() - lexer.rest.len())
        };
        self.bytes_left -= used;
        if self.bytes_left == 0 {
            return Err(PdfError::StructureLimit("cross-reference bytes"));
        }
        Ok(trailer)
    }
}

fn stream_entries(
    dict: &Dict,
    mut data: &[u8],
    entries: &mut BTreeMap<u32, Entry>,
    remaining: &mut usize,
) -> Result<(), PdfError> {
    let array = |key: &[u8]| -> Result<Vec<usize>, PdfError> {
        let Some(Value::Array(values)) = dict.get(key) else {
            return Err(PdfError::Malformed("missing xref array"));
        };
        values
            .iter()
            .map(|v| v.as_uint().ok_or(PdfError::Malformed("invalid xref array")))
            .collect()
    };
    let widths = array(b"W")?;
    if widths.len() != 3 || widths.iter().any(|&w| w > 8) || widths == [0, 0, 0] {
        return Err(PdfError::Malformed("invalid xref field widths"));
    }
    let size = field(dict, b"Size")?.ok_or(PdfError::Malformed("missing xref Size"))?;
    let ranges = if dict.contains_key(b"Index".as_slice()) {
        array(b"Index")?
    } else {
        vec![0, size]
    };
    if !ranges.len().is_multiple_of(2) {
        return Err(PdfError::Malformed("invalid xref ranges"));
    }
    for pair in ranges.chunks_exact(2) {
        let end = pair[0]
            .checked_add(pair[1])
            .filter(|&end| end <= size)
            .ok_or(PdfError::Malformed("invalid xref range"))?;
        *remaining = remaining
            .checked_sub(pair[1])
            .ok_or(PdfError::StructureLimit("cross-reference entries"))?;
        for number in pair[0]..end {
            let mut fields = [1u64, 0, 0];
            for (dst, &width) in fields.iter_mut().zip(&widths) {
                if width > 0 {
                    let (bytes, tail) = data
                        .split_at_checked(width)
                        .ok_or(PdfError::Malformed("short xref stream"))?;
                    data = tail;
                    *dst = bytes.iter().fold(0, |n, &b| n << 8 | u64::from(b));
                }
            }
            let overflow = |_| PdfError::Malformed("xref field overflow");
            let entry = match fields[0] {
                0 => Entry::Free,
                1 => Entry::Used {
                    offset: usize::try_from(fields[1]).map_err(overflow)?,
                    generation: u16::try_from(fields[2]).map_err(overflow)?,
                },
                2 => Entry::Compressed {
                    stream: u32::try_from(fields[1]).map_err(overflow)?,
                    index: usize::try_from(fields[2]).map_err(overflow)?,
                },
                _ => return Err(PdfError::Unsupported("xref entry type")),
            };
            if entries
                .insert(u32::try_from(number).map_err(overflow)?, entry)
                .is_some()
            {
                return Err(PdfError::Malformed("duplicate xref entry"));
            }
        }
    }
    if !data.is_empty() {
        return Err(PdfError::Malformed("extra xref stream data"));
    }
    Ok(())
}

pub(super) fn stream_bytes<'a>(lexer: &mut Lexer<'a>, length: usize) -> Result<&'a [u8], PdfError> {
    let bytes = lexer
        .rest
        .strip_prefix(b"\r\n")
        .or_else(|| lexer.rest.strip_prefix(b"\n"))
        .ok_or(PdfError::Malformed("missing line break after stream"))?;
    let (raw, tail) = bytes
        .split_at_checked(length)
        .ok_or(PdfError::Malformed("truncated stream"))?;
    lexer.rest = tail
        .strip_prefix(b"\r\n")
        .or_else(|| tail.strip_prefix(b"\n"))
        .or_else(|| tail.strip_prefix(b"\r"))
        .unwrap_or(tail);
    if !lexer.rest.starts_with(b"endstream") {
        return Err(PdfError::Malformed("invalid stream length or terminator"));
    }
    lexer.require(b"endstream")?;
    lexer.require(b"endobj")?;
    Ok(raw)
}

fn xref_start(bytes: &[u8]) -> Result<usize, PdfError> {
    let end = bytes
        .iter()
        .rposition(|&byte| !space(byte))
        .map_or(0, |index| index + 1);
    let tail = bytes[..end]
        .strip_suffix(b"%%EOF")
        .ok_or(PdfError::Malformed("missing PDF EOF marker"))?;
    let start = tail
        .windows(b"startxref".len())
        .rposition(|word| word == b"startxref")
        .ok_or(PdfError::Malformed("missing startxref"))?;
    let after = &tail[start + b"startxref".len()..];
    let mut lexer = Lexer::new(after);
    let offset = lexer.uint()?;
    if trim_space(lexer.rest).is_empty() {
        Ok(offset)
    } else {
        Err(PdfError::Malformed("invalid startxref"))
    }
}

fn read_xref(
    section: &[u8],
    index: &mut BTreeMap<u32, Entry>,
    entries_left: &mut usize,
) -> Result<(Dict, usize), PdfError> {
    let mut lexer = Lexer::new(section);
    lexer.require(b"xref")?;
    let mut seen = BTreeSet::new();
    loop {
        let word = lexer.word()?;
        if word == b"trailer" {
            return match lexer.value()? {
                Value::Dict(trailer) => Ok((trailer, section.len() - lexer.rest.len())),
                _ => Err(PdfError::Malformed("invalid trailer dictionary")),
            };
        }
        let first = unsigned(word).ok_or(PdfError::Malformed("invalid xref subsection"))?;
        let count = lexer.uint()?;
        let end = first
            .checked_add(count)
            .ok_or(PdfError::Malformed("xref range overflow"))?;
        *entries_left = entries_left
            .checked_sub(count)
            .ok_or(PdfError::StructureLimit("cross-reference entries"))?;
        for number in first..end {
            let number =
                u32::try_from(number).map_err(|_| PdfError::Malformed("object number overflow"))?;
            if !seen.insert(number) {
                return Err(PdfError::Malformed("duplicate xref entry"));
            }
            let offset = lexer.uint()?;
            let generation = u16::try_from(lexer.uint()?)
                .map_err(|_| PdfError::Malformed("invalid xref generation"))?;
            let entry = match lexer.word()? {
                b"n" => Entry::Used { offset, generation },
                b"f" => Entry::Free,
                _ => return Err(PdfError::Malformed("invalid xref entry state")),
            };
            index.entry(number).or_insert(entry);
        }
    }
}
