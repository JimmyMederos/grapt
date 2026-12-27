//! Advances in text space, with compact CID intervals for large fonts.
use super::filters::take_budget;
use super::objects::Document;
use super::syntax::{Dict, Value};
use super::PdfError;
use std::cell::Cell;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Widths {
    default: Option<f64>,
    // First code -> (last code, width in ems). Intervals never overlap.
    entries: BTreeMap<u32, (u32, f64)>,
}

#[derive(Default)]
pub(super) struct Advance {
    pub ems: f64,
    pub glyphs: usize,
    pub spaces: usize,
    pub missing: bool,
}

impl Widths {
    pub fn simple(doc: &Document<'_>, font: &Dict, budget: &Cell<usize>) -> Result<Self, PdfError> {
        let mut widths = Self::default();
        let scale = match (
            font.get(b"Subtype".as_slice()).and_then(Value::name),
            font.get(b"FontMatrix".as_slice()),
        ) {
            (Some(b"Type3"), Some(matrix)) => doc.with_array(matrix, |values| {
                values
                    .first()
                    .and_then(Value::as_number)
                    .ok_or(PdfError::Malformed("invalid Type3 font matrix"))
            })?,
            _ => 0.001,
        };
        if matches!(
            font.get(b"BaseFont".as_slice()).and_then(Value::name),
            Some(b"Courier" | b"Courier-Bold" | b"Courier-Oblique" | b"Courier-BoldOblique")
        ) {
            widths.default = Some(0.6);
        }
        if let Some(values) = font
            .get(b"Widths".as_slice())
            .filter(|v| !matches!(v, Value::Null))
        {
            let first = font
                .get(b"FirstChar".as_slice())
                .and_then(Value::as_uint)
                .unwrap_or(0);
            let last = font
                .get(b"LastChar".as_slice())
                .and_then(Value::as_uint)
                .unwrap_or(255)
                .min(255);
            doc.with_array(values, |items| {
                for (index, value) in (first..=last).zip(items) {
                    if let Some(width) = value.as_number() {
                        widths.insert(index as u32, index as u32, width * scale, budget)?;
                    }
                }
                Ok(())
            })?;
        }
        Ok(widths)
    }

    pub fn identity(
        doc: &Document<'_>,
        font: &Dict,
        budget: &Cell<usize>,
    ) -> Result<Self, PdfError> {
        let Some(descendants) = font.get(b"DescendantFonts".as_slice()) else {
            return Ok(Self::default());
        };
        doc.with_array(descendants, |items| {
            let child = items
                .first()
                .ok_or(PdfError::Malformed("missing descendant font"))?;
            doc.with_dict(child, |cid| {
                let default = match cid.get(b"DW".as_slice()) {
                    Some(Value::Ref(id)) => doc.object(*id)?.value.as_number(),
                    value => value.and_then(Value::as_number),
                };
                let mut widths = Self {
                    default: Some(default.unwrap_or(1000.0) / 1000.),
                    ..Self::default()
                };
                if let Some(w) = cid
                    .get(b"W".as_slice())
                    .filter(|v| !matches!(v, Value::Null))
                {
                    // Optional metrics must not exhaust the Unicode mapping
                    // budget or leave a partial map with misleading defaults.
                    let remaining = Cell::new(budget.get());
                    match doc.with_array(w, |items| widths.cid_widths(doc, items, &remaining)) {
                        Ok(()) => budget.set(remaining.get()),
                        Err(PdfError::Malformed(_) | PdfError::StructureLimit("font widths")) => {
                            return Ok(Self::default())
                        }
                        Err(error) => return Err(error),
                    }
                }
                Ok(widths)
            })
        })
    }

    fn insert(
        &mut self,
        first: u32,
        last: u32,
        width: f64,
        budget: &Cell<usize>,
    ) -> Result<(), PdfError> {
        if first > last
            || !width.is_finite()
            || self
                .entries
                .range(..=last)
                .next_back()
                .is_some_and(|(_, &(end, _))| end >= first)
        {
            return Err(PdfError::Malformed("invalid font width interval"));
        }
        take_budget(budget, 32, PdfError::StructureLimit("font widths"))?;
        self.entries.insert(first, (last, width));
        Ok(())
    }

    // W contains either a starting CID and an array, or first CID, last CID and width.
    fn cid_widths(
        &mut self,
        doc: &Document<'_>,
        items: &[Value],
        budget: &Cell<usize>,
    ) -> Result<(), PdfError> {
        let mut fields = items.iter();
        let cid = |item: &Value| {
            item.as_uint()
                .and_then(|n| u16::try_from(n).ok())
                .map(u32::from)
                .ok_or(PdfError::Malformed("invalid CID width index"))
        };
        let width = |item: &Value| {
            item.as_number()
                .map(|w| w / 1000.)
                .ok_or(PdfError::Malformed("invalid CID width"))
        };
        while let Some(start) = fields.next() {
            let first = cid(start)?;
            let second = fields
                .next()
                .ok_or(PdfError::Malformed("missing CID width"))?;
            if matches!(second, Value::Array(_) | Value::Ref(_)) {
                doc.with_array(second, |array| {
                    if array.len() > (65536 - first) as usize {
                        return Err(PdfError::Malformed("CID width array exceeds code space"));
                    }
                    for (code, item) in (first..).zip(array) {
                        self.insert(code, code, width(item)?, budget)?;
                    }
                    Ok(())
                })?;
            } else {
                let last = cid(second)?;
                let value = fields
                    .next()
                    .ok_or(PdfError::Malformed("missing CID range width"))?;
                self.insert(first, last, width(value)?, budget)?;
            }
        }
        Ok(())
    }

    pub fn get(&self, code: u32) -> Option<f64> {
        self.entries
            .range(..=code)
            .next_back()
            .filter(|(_, (last, _))| code <= *last)
            .map(|(_, (_, width))| *width)
            .or(self.default)
    }

    pub fn measure(&self, code: &[u8], advance: &mut Advance) -> Result<(), PdfError> {
        let value = code.iter().fold(0, |n, &byte| n << 8 | u32::from(byte));
        let width = self.get(value);
        advance.glyphs += 1;
        advance.spaces += usize::from(code == b" ");
        advance.missing |= width.is_none();
        advance.ems += width.unwrap_or(0.5);
        if !advance.ems.is_finite() {
            return Err(PdfError::Malformed("non-finite glyph advance"));
        }
        Ok(())
    }
}
