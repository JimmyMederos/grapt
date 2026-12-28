//! Resolve indirect objects, caching only decoded object streams. Compressed
//! members are parsed on demand and never decrypted a second time.
use super::filters::{decode, take_budget};
use super::security::Security;
use super::syntax::{Dict, Lexer, ObjectId, Value};
use super::xref::{stream_bytes, Entry, Index, MAX_XREF_ENTRIES};
use super::{PdfError, MAX_DECODED_BYTES, MAX_PDF_BYTES};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

pub(super) struct Document<'a> {
    bytes: &'a [u8],
    index: Index,
    object_bytes: Cell<usize>,
    pub decoded_bytes: Cell<usize>,
    compressed: RefCell<BTreeMap<u32, Members>>,
    members_left: Cell<usize>,
    security: Option<Security>,
}

pub(super) struct Object<'a> {
    pub value: Value,
    pub(super) stream: Option<&'a [u8]>,
    id: ObjectId,
}

impl<'a> Document<'a> {
    pub fn read(bytes: &'a [u8]) -> Result<Self, PdfError> {
        let decoded_bytes = Cell::new(MAX_DECODED_BYTES);
        let index = Index::read(bytes, &decoded_bytes)?;
        let mut doc = Self {
            bytes,
            index,
            object_bytes: Cell::new(2 * MAX_PDF_BYTES),
            decoded_bytes,
            compressed: RefCell::default(),
            members_left: Cell::new(MAX_XREF_ENTRIES),
            security: None,
        };
        if let Some(encrypt) = doc.index.encrypt.take() {
            let dict = match encrypt {
                Value::Dict(dict) => dict,
                Value::Ref(id)
                    if matches!(doc.index.entries.get(&id.number), Some(Entry::Used { .. })) =>
                {
                    doc.dictionary(id).map_err(|_| PdfError::Encrypted)?
                }
                _ => return Err(PdfError::Encrypted),
            };
            doc.security = Some(Security::open(&dict, doc.index.id.as_deref())?);
        }
        Ok(doc)
    }

    // The catalog, xref and page tree have a separate budget. Start the
    // selected page pass once, retaining the bounded object stream cache.
    pub fn begin_render(&mut self) {
        self.decoded_bytes.set(MAX_DECODED_BYTES);
        self.object_bytes.set(2 * MAX_PDF_BYTES);
        self.members_left.set(MAX_XREF_ENTRIES);
        if let Some(security) = &mut self.security {
            security.begin_render();
        }
    }

    pub fn with_array<T>(
        &self,
        value: &Value,
        read: impl FnOnce(&[Value]) -> Result<T, PdfError>,
    ) -> Result<T, PdfError> {
        let object;
        let value = if let Value::Ref(id) = value {
            object = self.object(*id)?;
            &object.value
        } else {
            value
        };
        match value {
            Value::Array(items) => read(items),
            _ => Err(PdfError::Malformed("expected array")),
        }
    }

    pub fn catalog(&self) -> Result<Dict, PdfError> {
        self.dictionary(self.index.root)
    }

    pub fn dictionary(&self, id: ObjectId) -> Result<Dict, PdfError> {
        match self.object(id)?.value {
            Value::Dict(dict) => Ok(dict),
            _ => Err(PdfError::Malformed("expected an indirect dictionary")),
        }
    }

    pub fn object(&self, id: ObjectId) -> Result<Object<'a>, PdfError> {
        self.resolve(id, 0)
    }

    fn resolve(&self, id: ObjectId, depth: usize) -> Result<Object<'a>, PdfError> {
        if depth > 8 {
            return Err(PdfError::StructureLimit("indirect stream references"));
        }
        if let Some(&Entry::Compressed { stream, index }) = self.index.entries.get(&id.number) {
            if id.generation != 0
                || !matches!(
                    self.index.entries.get(&stream),
                    Some(Entry::Used { generation: 0, .. })
                )
            {
                return Err(PdfError::Malformed("invalid compressed object reference"));
            }
            if !self.compressed.borrow().contains_key(&stream) {
                let container = self.resolve(
                    ObjectId {
                        number: stream,
                        generation: 0,
                    },
                    depth + 1,
                )?;
                let dict = container
                    .value
                    .dict()
                    .ok_or(PdfError::Malformed("missing ObjStm dictionary"))?;
                let members = Members::read(dict, self.decode(&container)?, &self.members_left)?;
                self.compressed.borrow_mut().insert(stream, members);
            }
            let cache = self.compressed.borrow();
            let members = cache
                .get(&stream)
                .ok_or(PdfError::Malformed("missing object stream"))?;
            let value = members.value(id.number, index, &self.object_bytes)?;
            return Ok(Object {
                id,
                value,
                stream: None,
            });
        }
        let mut lexer = self.object_lexer(id)?;
        let mut value = lexer.value()?;
        let stream = match lexer.word()? {
            b"endobj" => None,
            b"stream" => {
                let length = value
                    .dict()
                    .and_then(|dict| dict.get(b"Length".as_slice()))
                    .ok_or(PdfError::Malformed("missing stream length"))?;
                let length = match length {
                    Value::Ref(other) => self.resolve(*other, depth + 1)?.value.as_uint(),
                    _ => length.as_uint(),
                }
                .ok_or(PdfError::Malformed("invalid stream length"))?;
                Some(stream_bytes(&mut lexer, length)?)
            }
            _ => return Err(PdfError::Malformed("missing endobj or stream")),
        };
        if let Some(security) = &self.security {
            // Cross-reference streams also carry unencrypted trailer strings (ID).
            let xref = stream.is_some()
                && value
                    .dict()
                    .and_then(|dict| dict.get(b"Type".as_slice()))
                    .and_then(Value::name)
                    == Some(b"XRef");
            if !xref {
                security.strings(id, &mut value)?;
            }
        }
        Ok(Object { id, value, stream })
    }

    pub fn decode(&self, object: &Object<'_>) -> Result<Vec<u8>, PdfError> {
        let Some(dict) = object.value.dict() else {
            return Err(PdfError::Malformed("missing stream dictionary"));
        };
        let mut raw = object
            .stream
            .ok_or(PdfError::Malformed("expected a stream"))?
            .to_vec();
        if let Some(security) = &self.security {
            security.stream(object.id, dict, &mut raw)?;
        }
        decode(dict, raw, &self.decoded_bytes)
    }
    fn object_lexer(&self, id: ObjectId) -> Result<Lexer<'a>, PdfError> {
        let Some(Entry::Used { offset, generation }) = self.index.entries.get(&id.number).copied()
        else {
            return Err(PdfError::Malformed("missing indirect object"));
        };
        if generation != id.generation {
            return Err(PdfError::Malformed("object generation mismatch"));
        }
        let end = self
            .index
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
}

struct Members {
    data: Vec<u8>,
    spans: Vec<(u32, usize)>,
}

impl Members {
    fn read(dict: &Dict, data: Vec<u8>, remaining: &Cell<usize>) -> Result<Self, PdfError> {
        if dict.get(b"Type".as_slice()).and_then(Value::name) != Some(b"ObjStm") {
            return Err(PdfError::Malformed("expected ObjStm"));
        }
        let field = |key: &[u8]| {
            dict.get(key)
                .and_then(Value::as_uint)
                .ok_or(PdfError::Malformed("invalid ObjStm header"))
        };
        let count = field(b"N")?;
        take_budget(
            remaining,
            count,
            PdfError::StructureLimit("compressed object count"),
        )?;
        let first = field(b"First")?;
        let mut lexer = Lexer::new(
            data.get(..first)
                .ok_or(PdfError::Malformed("short object stream"))?,
        );
        let mut spans = Vec::with_capacity(count);
        for _ in 0..count {
            let id = u32::try_from(lexer.uint()?)
                .map_err(|_| PdfError::Malformed("invalid compressed object number"))?;
            let start = first
                .checked_add(lexer.uint()?)
                .filter(|&n| n < data.len())
                .ok_or(PdfError::Malformed("invalid object stream offset"))?;
            if spans.last().is_some_and(|&(_, prior)| prior >= start) {
                return Err(PdfError::Malformed("unordered object stream offsets"));
            }
            spans.push((id, start));
        }
        if lexer.next()?.is_some() {
            return Err(PdfError::Malformed("extra object stream header entries"));
        }
        Ok(Self { data, spans })
    }

    fn value(&self, number: u32, index: usize, budget: &Cell<usize>) -> Result<Value, PdfError> {
        let &(_, start) = self
            .spans
            .get(index)
            .filter(|(id, _)| *id == number)
            .ok_or(PdfError::Malformed("compressed object identity mismatch"))?;
        let end = self
            .spans
            .get(index + 1)
            .map_or(self.data.len(), |&(_, offset)| offset);
        take_budget(
            budget,
            end - start,
            PdfError::StructureLimit("indirect object bytes"),
        )?;
        let mut lexer = Lexer::new(&self.data[start..end]);
        let value = lexer.value()?;
        if lexer.next()?.is_some() {
            return Err(PdfError::Malformed("extra compressed object data"));
        }
        Ok(value)
    }
}
