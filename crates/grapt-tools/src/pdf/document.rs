use super::content::{Rendered, Text};
use super::filters::take_budget;
use super::font::Encoding;
use super::layout::Style;
use super::objects::Document;
use super::syntax::{Dict, ObjectId, Value};
use super::{PageRange, PageReport, PdfError, PdfPage, MAX_DECODED_BYTES};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

const MAX_PAGE_NODES: usize = 4096;
const MAX_PAGE_DEPTH: usize = 32;
const MAX_CONTENT_STREAMS: usize = 1024;

struct Extraction {
    fonts: RefCell<BTreeMap<ObjectId, Rc<Encoding>>>,
    text: Cell<usize>,
    mappings: Cell<usize>,
}

impl Default for Extraction {
    fn default() -> Self {
        Self {
            fonts: RefCell::default(),
            text: Cell::new(MAX_DECODED_BYTES),
            mappings: Cell::new(MAX_DECODED_BYTES),
        }
    }
}

#[derive(Default)]
struct Pages {
    visited: BTreeSet<ObjectId>,
    count: usize,
    selected: Vec<Selected>,
}

struct Selected {
    number: usize,
    contents: Option<Value>,
    resources: Option<Rc<Value>>,
}

struct Resources<'a> {
    local: Option<&'a Value>,
    parent: Option<&'a Resources<'a>>,
}

impl Document<'_> {
    pub fn extract(mut self, selection: &PageRange) -> Result<PageReport, PdfError> {
        let catalog = self.catalog()?;
        if catalog.get(b"Type".as_slice()).and_then(Value::name) != Some(b"Catalog") {
            return Err(PdfError::Malformed("invalid catalog"));
        }
        let root = reference_field(&catalog, b"Pages")?;
        let mut pages = Pages::default();
        let walk = self.walk(root, None, 0, selection, &mut pages);
        if walk.is_ok() {
            if let Some(&requested) = selection
                .starts
                .iter()
                .find(|&&number| number > pages.count)
            {
                return Err(PdfError::PageOutOfBounds {
                    requested,
                    available: pages.count,
                });
            }
        }
        self.begin_render();
        let extraction = Extraction::default();
        let clamped = walk.is_ok() && selection.pages.last().is_some_and(|&end| end > pages.count);
        let mut report = PageReport {
            clamped_to: clamped.then_some(pages.count),
            pages: Vec::new(),
            unreadable: Vec::new(),
            warnings: Vec::new(),
        };
        for page in pages.selected {
            let number = page.number;
            match self.page_text(
                page.contents.as_ref(),
                page.resources.as_deref(),
                &extraction,
            ) {
                Ok(Rendered { text, unmapped }) => {
                    // Decide after all nested forms have contributed. Blank
                    // pages remain readable, replacement-only pages do not.
                    if !unmapped.is_empty()
                        && !text
                            .chars()
                            .any(|c| c != char::REPLACEMENT_CHARACTER && !c.is_whitespace())
                    {
                        report
                            .unreadable
                            .push((number, PdfError::Unsupported("font encoding")));
                        continue;
                    }
                    for name in unmapped {
                        report.warnings.push((
                            number,
                            format!("font {name} lacks a Unicode mapping for some glyphs. Replaced them with U+FFFD."),
                        ));
                    }
                    take_budget(
                        &extraction.text,
                        text.len(),
                        PdfError::StructureLimit("extracted text"),
                    )?;
                    report.pages.push(PdfPage { number, text });
                }
                Err(error) => report.unreadable.push((number, error)),
            }
        }
        if let Err(error) = walk {
            // After a broken subtree the remaining page numbers cannot be trusted.
            let mut missing = selection.pages.iter().copied().filter(|&n| n > pages.count);
            let Some(first) = missing.next() else {
                return Err(error);
            };
            report.unreadable.push((first, error));
            report
                .unreadable
                .extend(missing.map(|n| (n, PdfError::Malformed("incomplete page tree"))));
        }
        if report.pages.is_empty() {
            return Err(report
                .unreadable
                .into_iter()
                .next()
                .map_or(PdfError::Malformed("no selected pages"), |(_, error)| error));
        }
        Ok(report)
    }

    fn walk(
        &self,
        id: ObjectId,
        inherited_resources: Option<&Rc<Value>>,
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
        let mut node = self.dictionary(id)?;
        let resources = node.remove(b"Resources".as_slice()).map(Rc::new);
        let resources = resources.as_ref().or(inherited_resources);
        match node.get(b"Type".as_slice()).and_then(Value::name) {
            Some(b"Pages") => {
                let kids = node
                    .get(b"Kids".as_slice())
                    .ok_or(PdfError::Malformed("page tree has no Kids array"))?;
                let before = pages.count;
                self.with_array(kids, |children| {
                    for child in children {
                        if pages.selected.len() == selection.pages.len() {
                            return Ok(());
                        }
                        let child = child
                            .reference()
                            .ok_or(PdfError::Malformed("invalid page tree child"))?;
                        self.walk(child, resources, depth + 1, selection, pages)?;
                    }
                    // Once the selection is complete no ancestor's Count is
                    // needed. Writers sometimes leave stale counts behind.
                    if pages.selected.len() < selection.pages.len() {
                        let count = match node.get(b"Count".as_slice()) {
                            Some(Value::Ref(id)) => self.object(*id)?.value.as_uint(),
                            value => value.and_then(Value::as_uint),
                        };
                        if count != Some(pages.count - before) {
                            return Err(PdfError::Malformed("incorrect page tree count"));
                        }
                    }
                    Ok(())
                })?;
            }
            Some(b"Page") if depth != 0 => {
                pages.count += 1;
                if selection.pages.contains(&pages.count) {
                    pages.selected.push(Selected {
                        number: pages.count,
                        contents: node.remove(b"Contents".as_slice()),
                        resources: resources.cloned(),
                    });
                }
            }
            _ => return Err(PdfError::Malformed("invalid page tree node type")),
        }
        Ok(())
    }

    fn page_text(
        &self,
        contents: Option<&Value>,
        resources: Option<&Value>,
        extraction: &Extraction,
    ) -> Result<Rendered, PdfError> {
        let mut bytes = Vec::new();
        match contents {
            None | Some(Value::Null) => {}
            Some(Value::Array(streams)) => self.extract_streams(streams, &mut bytes)?,
            Some(Value::Ref(id)) => {
                let object = self.object(*id)?;
                if let Value::Array(streams) = &object.value {
                    self.extract_streams(streams, &mut bytes)?;
                } else {
                    bytes.extend_from_slice(&self.decode(&object)?);
                }
            }
            Some(_) => return Err(PdfError::Malformed("invalid page Contents")),
        }
        let context = Resources {
            local: resources,
            parent: None,
        };
        self.render(
            &bytes,
            &context,
            extraction,
            Style::default(),
            &[],
            extraction.text.get(),
        )
    }

    fn extract_streams(&self, streams: &[Value], bytes: &mut Vec<u8>) -> Result<(), PdfError> {
        if streams.len() > MAX_CONTENT_STREAMS {
            return Err(PdfError::StructureLimit("streams per page"));
        }
        for stream in streams {
            let id = stream
                .reference()
                .ok_or(PdfError::Malformed("invalid content stream reference"))?;
            bytes.extend_from_slice(&self.decode(&self.object(id)?)?);
            // Stream boundaries separate tokens.
            take_budget(&self.decoded_bytes, 1, PdfError::StreamBudgetExceeded)?;
            bytes.push(b'\n');
        }
        Ok(())
    }

    fn render(
        &self,
        bytes: &[u8],
        resources: &Resources<'_>,
        extraction: &Extraction,
        style: Style,
        stack: &[ObjectId],
        limit: usize,
    ) -> Result<Rendered, PdfError> {
        let mut text = Text::new(style, limit);
        text.read(
            bytes,
            &self.decoded_bytes,
            |name| {
                self.resource(resources, b"Font", name, |resource| {
                    self.font(resource, extraction)
                })
            },
            &|name, inherited, remaining| {
                let id = self.resource(resources, b"XObject", name, |value| {
                    value
                        .reference()
                        .ok_or(PdfError::Malformed("expected XObject reference"))
                })?;
                if stack.contains(&id) {
                    return Err(PdfError::Malformed("cyclic form XObject"));
                }
                let object = self.object(id)?;
                let dict = object
                    .value
                    .dict()
                    .ok_or(PdfError::Malformed("expected XObject dictionary"))?;
                match dict.get(b"Subtype".as_slice()).and_then(Value::name) {
                    Some(b"Image") => Ok(Rendered::default()),
                    Some(b"Form") => {
                        if stack.len() >= 8 {
                            return Err(PdfError::StructureLimit("form recursion"));
                        }
                        let mut nested = stack.to_vec();
                        nested.push(id);
                        let context = Resources {
                            local: dict.get(b"Resources".as_slice()),
                            parent: Some(resources),
                        };
                        self.render(
                            &self.decode(&object)?,
                            &context,
                            extraction,
                            inherited,
                            &nested,
                            remaining,
                        )
                    }
                    _ => Err(PdfError::Unsupported("XObject subtype")),
                }
            },
        )?;
        text.finish()
    }

    // Resource names are local to a page or form. Only the indirect
    // identity can safely share a decoded map across those boundaries.
    fn font(&self, resource: &Value, extraction: &Extraction) -> Result<Rc<Encoding>, PdfError> {
        if let Some(id) = resource.reference() {
            if let Some(font) = extraction.fonts.borrow().get(&id) {
                return Ok(font.clone());
            }
        }
        let encoding = self
            .with_dict(resource, |font| {
                let map = match font.get(b"ToUnicode".as_slice()) {
                    Some(Value::Ref(id)) => Some(self.decode(&self.object(*id)?)?),
                    _ => None,
                };
                Encoding::new(self, font, map.as_deref(), &extraction.mappings)
            })
            .map(Rc::new)?;
        if let Some(id) = resource.reference() {
            extraction.fonts.borrow_mut().insert(id, encoding.clone());
        }
        Ok(encoding)
    }

    fn resource<T>(
        &self,
        resources: &Resources<'_>,
        category: &[u8],
        name: &[u8],
        read: impl Fn(&Value) -> Result<T, PdfError>,
    ) -> Result<T, PdfError> {
        let mut current = Some(resources);
        while let Some(context) = current {
            current = context.parent;
            let Some(local) = context.local else {
                continue;
            };
            let found = self.with_dict(local, |resources| {
                let Some(group) = resources.get(category) else {
                    return Ok(None);
                };
                self.with_dict(group, |dict| dict.get(name).map(&read).transpose())
            })?;
            if let Some(value) = found {
                return Ok(value);
            }
        }
        Err(PdfError::Malformed("missing named resource"))
    }

    pub(super) fn with_dict<T>(
        &self,
        value: &Value,
        read: impl FnOnce(&Dict) -> Result<T, PdfError>,
    ) -> Result<T, PdfError> {
        match value {
            Value::Dict(dict) => read(dict),
            Value::Ref(id) => read(&self.dictionary(*id)?),
            _ => Err(PdfError::Malformed("missing resource dictionary")),
        }
    }
}

fn reference_field(dict: &Dict, key: &[u8]) -> Result<ObjectId, PdfError> {
    dict.get(key)
        .and_then(Value::reference)
        .ok_or(PdfError::Malformed("missing required object reference"))
}
