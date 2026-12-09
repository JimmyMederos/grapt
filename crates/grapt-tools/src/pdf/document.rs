use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use flate2::{Decompress, FlushDecompress, Status};

use super::content::{Encoding, Text};
use super::syntax::{space, trim_space, unsigned, Dict, Lexer, ObjectId, Value};
use super::{PageRange, PdfError, PdfPage, MAX_DECODED_BYTES, MAX_PDF_BYTES};

const MAX_XREF_ENTRIES: usize = 65_536;
const MAX_XREF_SECTIONS: usize = 32;
const MAX_PAGE_NODES: usize = 4096;
const MAX_PAGE_DEPTH: usize = 32;
const MAX_CONTENT_STREAMS: usize = 1024;
const OBJECT_BYTE_BUDGET: usize = 2 * MAX_PDF_BYTES;

pub(super) struct Document<'a> {
    bytes: &'a [u8],
    xref: BTreeMap<u32, Entry>,
    offsets: BTreeSet<usize>,
    root: ObjectId,
    object_bytes: Cell<usize>,
    decoded_bytes: Cell<usize>,
}

#[derive(Clone, Copy)]
enum Entry {
    Free,
    Used { offset: usize, generation: u16 },
}

struct Object<'a> {
    value: Value<'a>,
    stream: Option<&'a [u8]>,
}

#[derive(Default)]
struct Pages {
    visited: BTreeSet<ObjectId>,
    count: usize,
    selected: Vec<PdfPage>,
}

impl<'a> Document<'a> {
    pub fn read(bytes: &'a [u8]) -> Result<Self, PdfError> {
        if !bytes.starts_with(b"%PDF-") {
            return Err(PdfError::Malformed("missing PDF header"));
        }
        let mut offset = xref_start(bytes)?;
        let mut offsets = BTreeSet::new();
        let mut xref = BTreeMap::new();
        let mut root = None;
        let mut entries_left = MAX_XREF_ENTRIES;
        let mut xref_bytes_left = MAX_PDF_BYTES;
        loop {
            if offsets.len() == MAX_XREF_SECTIONS {
                return Err(PdfError::StructureLimit("cross-reference sections"));
            }
            if !offsets.insert(offset) {
                return Err(PdfError::Malformed("cyclic cross-reference sections"));
            }
            let section = bytes
                .get(offset..)
                .ok_or(PdfError::Malformed("xref offset outside file"))?;
            let section = &section[..section.len().min(xref_bytes_left)];
            let (trailer, consumed) = read_xref(section, &mut xref, &mut entries_left)?;
            xref_bytes_left -= consumed;
            if xref_bytes_left == 0 {
                return Err(PdfError::StructureLimit("cross-reference bytes"));
            }
            if trailer.contains_key(b"Encrypt".as_slice()) {
                return Err(PdfError::Encrypted);
            }
            if trailer.contains_key(b"XRefStm".as_slice()) {
                return Err(PdfError::Unsupported("hybrid cross-reference streams"));
            }
            if let (None, Some(value)) = (root, trailer.get(b"Root".as_slice())) {
                root = Some(
                    value
                        .reference()
                        .ok_or(PdfError::Malformed("invalid trailer root"))?,
                );
            }
            let Some(previous) = trailer.get(b"Prev".as_slice()) else {
                break;
            };
            offset = previous
                .as_uint()
                .ok_or(PdfError::Malformed("invalid previous xref offset"))?;
        }
        for entry in xref.values() {
            match entry {
                Entry::Used { offset, .. }
                    if *offset >= bytes.len() || !offsets.insert(*offset) =>
                {
                    return Err(PdfError::Malformed("invalid or shared object offset"));
                }
                Entry::Used { .. } | Entry::Free => {}
            }
        }
        Ok(Self {
            bytes,
            xref,
            offsets,
            root: root.ok_or(PdfError::Malformed("missing trailer root"))?,
            object_bytes: Cell::new(OBJECT_BYTE_BUDGET),
            decoded_bytes: Cell::new(MAX_DECODED_BYTES),
        })
    }

    pub fn extract(&self, selection: &PageRange) -> Result<Vec<PdfPage>, PdfError> {
        let catalog = self.dictionary(self.root)?;
        if catalog.get(b"Type".as_slice()).and_then(Value::name) != Some(b"Catalog") {
            return Err(PdfError::Malformed("invalid catalog"));
        }
        let root = reference_field(&catalog, b"Pages")?;
        let mut pages = Pages::default();
        self.walk(root, None, 0, selection, &mut pages)?;
        if let Some(&requested) = selection.0.iter().find(|&&number| number > pages.count) {
            return Err(PdfError::PageOutOfBounds {
                requested,
                available: pages.count,
            });
        }
        Ok(pages.selected)
    }

    fn walk(
        &self,
        id: ObjectId,
        inherited_resources: Option<&Value<'a>>,
        depth: usize,
        selection: &PageRange,
        pages: &mut Pages,
    ) -> Result<(), PdfError> {
        if depth > MAX_PAGE_DEPTH || pages.visited.len() >= MAX_PAGE_NODES {
            return Err(PdfError::StructureLimit("page tree"));
        }
        if !pages.visited.insert(id) {
            return Err(PdfError::Malformed("cyclic or shared page tree node"));
        }
        let node = self.dictionary(id)?;
        let resources = node.get(b"Resources".as_slice()).or(inherited_resources);
        match node.get(b"Type".as_slice()).and_then(Value::name) {
            Some(b"Pages") => {
                let Some(Value::Array(children)) = node.get(b"Kids".as_slice()) else {
                    return Err(PdfError::Malformed("page tree has no Kids array"));
                };
                let before = pages.count;
                for child in children {
                    let child = child
                        .reference()
                        .ok_or(PdfError::Malformed("invalid page tree child"))?;
                    self.walk(child, resources, depth + 1, selection, pages)?;
                }
                if node.get(b"Count".as_slice()).and_then(Value::as_uint)
                    != Some(pages.count - before)
                {
                    return Err(PdfError::Malformed("incorrect page tree count"));
                }
            }
            Some(b"Page") if depth != 0 => {
                pages.count += 1;
                if selection.0.contains(&pages.count) {
                    let text = self.page_text(node.get(b"Contents".as_slice()), resources)?;
                    pages.selected.push(PdfPage {
                        number: pages.count,
                        text,
                    });
                }
            }
            _ => return Err(PdfError::Malformed("invalid page tree node type")),
        }
        Ok(())
    }

    fn page_text(
        &self,
        contents: Option<&Value<'a>>,
        resources: Option<&Value<'a>>,
    ) -> Result<String, PdfError> {
        let mut bytes = Vec::new();
        match contents {
            None | Some(Value::Null) => {}
            Some(Value::Array(streams)) => self.extract_streams(streams, &mut bytes)?,
            Some(Value::Ref(id)) => {
                let object = self.object(*id)?;
                if let Value::Array(streams) = &object.value {
                    self.extract_streams(streams, &mut bytes)?;
                } else {
                    bytes.extend_from_slice(&self.page_stream(object)?);
                }
            }
            Some(_) => return Err(PdfError::Malformed("invalid page Contents")),
        }
        let mut text = Text::default();
        text.read(
            &bytes,
            |font| self.font(resources, font),
            |name| self.image(resources, name),
        )?;
        text.finish()
    }

    fn extract_streams(&self, streams: &[Value<'a>], bytes: &mut Vec<u8>) -> Result<(), PdfError> {
        if streams.len() > MAX_CONTENT_STREAMS {
            return Err(PdfError::StructureLimit("streams per page"));
        }
        for stream in streams {
            let id = stream
                .reference()
                .ok_or(PdfError::Malformed("invalid content stream reference"))?;
            bytes.extend_from_slice(&self.page_stream(self.object(id)?)?);
            // Stream boundaries separate tokens.
            take_budget(&self.decoded_bytes, 1, PdfError::StreamBudgetExceeded)?;
            bytes.push(b'\n');
        }
        Ok(())
    }

    fn page_stream(&self, object: Object<'a>) -> Result<Cow<'a, [u8]>, PdfError> {
        let Object {
            value: Value::Dict(dict),
            stream: Some(raw),
        } = object
        else {
            return Err(PdfError::Malformed("page content is not a stream"));
        };
        self.decode_stream(&dict, raw)
    }

    fn font(&self, resources: Option<&Value<'a>>, name: &[u8]) -> Result<Encoding, PdfError> {
        self.with_resource(resources, b"Font", name, font_encoding)
    }

    fn image(&self, resources: Option<&Value<'a>>, name: &[u8]) -> Result<(), PdfError> {
        self.with_resource(resources, b"XObject", name, |object| {
            match object.get(b"Subtype".as_slice()).and_then(Value::name) {
                Some(b"Image") => Ok(()),
                Some(_) => Err(PdfError::Unsupported("non-image XObjects")),
                None => Err(PdfError::Malformed("XObject has no subtype")),
            }
        })
    }

    fn with_resource<T>(
        &self,
        resources: Option<&Value<'a>>,
        category: &[u8],
        name: &[u8],
        read: impl FnOnce(&Dict<'a>) -> Result<T, PdfError>,
    ) -> Result<T, PdfError> {
        self.with_dict(resources, |resources| {
            self.with_dict(resources.get(category), |group| {
                self.with_dict(group.get(name), read)
            })
        })
    }

    fn with_dict<T>(
        &self,
        value: Option<&Value<'a>>,
        read: impl FnOnce(&Dict<'a>) -> Result<T, PdfError>,
    ) -> Result<T, PdfError> {
        match value {
            Some(Value::Dict(dict)) => read(dict),
            Some(Value::Ref(id)) => read(&self.dictionary(*id)?),
            _ => Err(PdfError::Malformed("missing resource dictionary")),
        }
    }

    fn dictionary(&self, id: ObjectId) -> Result<Dict<'a>, PdfError> {
        match self.object(id)?.value {
            Value::Dict(dict) => Ok(dict),
            _ => Err(PdfError::Malformed("expected an indirect dictionary")),
        }
    }

    fn object(&self, id: ObjectId) -> Result<Object<'a>, PdfError> {
        let mut lexer = self.object_lexer(id)?;
        let value = lexer.value()?;
        let stream = match lexer.word()? {
            b"endobj" => None,
            b"stream" => Some(self.stream_bytes(&value, &mut lexer)?),
            _ => return Err(PdfError::Malformed("missing endobj or stream")),
        };
        Ok(Object { value, stream })
    }

    fn object_lexer(&self, id: ObjectId) -> Result<Lexer<'a>, PdfError> {
        let Some(Entry::Used { offset, generation }) = self.xref.get(&id.number).copied() else {
            return Err(PdfError::Malformed("missing indirect object"));
        };
        if generation != id.generation {
            return Err(PdfError::Malformed("object generation mismatch"));
        }
        let end = self
            .offsets
            .range((
                std::ops::Bound::Excluded(offset),
                std::ops::Bound::Unbounded,
            ))
            .next()
            .copied()
            .unwrap_or(self.bytes.len());
        let bytes = self
            .bytes
            .get(offset..end)
            .ok_or(PdfError::Malformed("invalid object span"))?;
        take_budget(
            &self.object_bytes,
            bytes.len(),
            PdfError::StructureLimit("indirect object bytes"),
        )?;
        let mut lexer = Lexer::new(bytes);
        if lexer.uint()? != id.number as usize || lexer.uint()? != usize::from(generation) {
            return Err(PdfError::Malformed("xref points to a different object"));
        }
        lexer.require(b"obj")?;
        Ok(lexer)
    }

    fn stream_bytes(&self, value: &Value<'a>, lexer: &mut Lexer<'a>) -> Result<&'a [u8], PdfError> {
        let Value::Dict(dict) = value else {
            return Err(PdfError::Malformed("stream lacks a dictionary"));
        };
        let length = dict
            .get(b"Length".as_slice())
            .ok_or(PdfError::Malformed("missing stream length"))?;
        let length = if let Value::Ref(id) = length {
            let mut length_object = self.object_lexer(*id)?;
            let length = length_object.uint()?;
            length_object.require(b"endobj")?;
            length
        } else {
            length
                .as_uint()
                .ok_or(PdfError::Malformed("invalid stream length"))?
        };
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

    fn decode_stream(&self, dict: &Dict<'_>, raw: &'a [u8]) -> Result<Cow<'a, [u8]>, PdfError> {
        let filter = match dict.get(b"Filter".as_slice()) {
            None | Some(Value::Null) => None,
            Some(Value::Array(filters)) if filters.is_empty() => None,
            Some(Value::Array(filters)) if filters.len() == 1 => filters.first(),
            Some(value) => Some(value),
        };
        let Some(filter) = filter else {
            take_budget(
                &self.decoded_bytes,
                raw.len(),
                PdfError::StreamBudgetExceeded,
            )?;
            return Ok(Cow::Borrowed(raw));
        };
        if filter.name() != Some(b"FlateDecode") {
            return Err(PdfError::Unsupported("stream filter"));
        }
        match dict.get(b"DecodeParms".as_slice()) {
            None | Some(Value::Null) => {}
            Some(Value::Array(params)) if matches!(params.as_slice(), [Value::Null]) => {}
            Some(Value::Dict(params))
                if params
                    .get(b"Predictor".as_slice())
                    .map_or(Some(1), Value::as_uint)
                    == Some(1) => {}
            _ => return Err(PdfError::Unsupported("stream decoding parameters")),
        }
        inflate(raw, &self.decoded_bytes).map(Cow::Owned)
    }
}

fn reference_field(dict: &Dict<'_>, key: &[u8]) -> Result<ObjectId, PdfError> {
    dict.get(key)
        .and_then(Value::reference)
        .ok_or(PdfError::Malformed("missing required object reference"))
}

fn standard_font(name: &[u8]) -> bool {
    matches!(
        name,
        b"Courier"
            | b"Courier-Bold"
            | b"Courier-Oblique"
            | b"Courier-BoldOblique"
            | b"Helvetica"
            | b"Helvetica-Bold"
            | b"Helvetica-Oblique"
            | b"Helvetica-BoldOblique"
            | b"Times-Roman"
            | b"Times-Bold"
            | b"Times-Italic"
            | b"Times-BoldItalic"
    )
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

fn read_xref<'a>(
    section: &'a [u8],
    index: &mut BTreeMap<u32, Entry>,
    entries_left: &mut usize,
) -> Result<(Dict<'a>, usize), PdfError> {
    let mut lexer = Lexer::new(section);
    let first = lexer.word()?;
    if first != b"xref" {
        if unsigned(first).is_some()
            && lexer.uint().is_ok()
            && lexer.require(b"obj").is_ok()
            && matches!(lexer.value(), Ok(Value::Dict(dict))
                if dict.get(b"Type".as_slice()).and_then(Value::name) == Some(b"XRef"))
        {
            return Err(PdfError::Unsupported("cross-reference streams"));
        }
        return Err(PdfError::Malformed("invalid cross-reference table"));
    }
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

fn take_budget(budget: &Cell<usize>, len: usize, error: PdfError) -> Result<(), PdfError> {
    budget.set(budget.get().checked_sub(len).ok_or(error)?);
    Ok(())
}

fn inflate(mut raw: &[u8], budget: &Cell<usize>) -> Result<Vec<u8>, PdfError> {
    let mut decoder = Decompress::new(true);
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let input_before = decoder.total_in();
        let output_before = decoder.total_out();
        let size = buffer.len().min(budget.get() + 1);
        let status = decoder
            .decompress(raw, &mut buffer[..size], FlushDecompress::None)
            .map_err(|_| PdfError::Malformed("invalid FlateDecode stream"))?;
        let consumed = (decoder.total_in() - input_before) as usize;
        let produced = (decoder.total_out() - output_before) as usize;
        take_budget(budget, produced, PdfError::StreamBudgetExceeded)?;
        output.extend_from_slice(&buffer[..produced]);
        raw = &raw[consumed..];
        if status == Status::StreamEnd {
            return if raw.is_empty() {
                Ok(output)
            } else {
                Err(PdfError::Malformed("extra bytes after FlateDecode stream"))
            };
        }
        if consumed == 0 && produced == 0 {
            return Err(PdfError::Malformed("truncated FlateDecode stream"));
        }
    }
}

fn font_encoding(font: &Dict<'_>) -> Result<Encoding, PdfError> {
    if font.contains_key(b"ToUnicode".as_slice()) {
        return Err(PdfError::Unsupported("custom ToUnicode maps"));
    }
    match font.get(b"Subtype".as_slice()).and_then(Value::name) {
        Some(b"Type1" | b"TrueType" | b"MMType1") => {}
        Some(_) => return Err(PdfError::Unsupported("font subtype")),
        None => return Err(PdfError::Malformed("font has no subtype")),
    }
    match font.get(b"Encoding".as_slice()) {
        Some(value) if value.name() == Some(b"WinAnsiEncoding") => Ok(Encoding::WinAnsi),
        Some(value) if value.name() == Some(b"StandardEncoding") => Ok(Encoding::Standard),
        None if font
            .get(b"BaseFont".as_slice())
            .and_then(Value::name)
            .is_some_and(standard_font) =>
        {
            Ok(Encoding::Standard)
        }
        _ => Err(PdfError::Unsupported("font encoding")),
    }
}
