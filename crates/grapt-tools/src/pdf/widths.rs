//! PDF font metrics in thousandths of a text space unit.
use super::filters::take_budget;
use super::objects::Document;
use super::syntax::{Dict, Value};
use super::PdfError;
use std::cell::Cell;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Widths {
    default: Option<f64>,
    entries: BTreeMap<u32, f64>,
}

#[derive(Default)]
pub(super) struct Advance {
    pub units: f64,
    pub glyphs: usize,
    pub spaces: usize,
    pub missing: bool,
}

impl Widths {
    pub fn read(
        doc: &Document<'_>,
        font: &Dict,
        composite: bool,
        budget: &Cell<usize>,
    ) -> Result<Self, PdfError> {
        let mut widths = Self::default();
        if composite {
            if let Some(descendants) = font.get(b"DescendantFonts".as_slice()) {
                doc.with_array(descendants, |items| {
                    let child = items
                        .first()
                        .ok_or(PdfError::Malformed("missing descendant font"))?;
                    doc.with_dict(child, |cid| {
                        widths.default = Some(
                            cid.get(b"DW".as_slice())
                                .and_then(Value::as_number)
                                .unwrap_or(1000.0),
                        );
                        if let Some(w) = cid.get(b"W".as_slice()) {
                            doc.with_array(w, |items| widths.cid_widths(items, budget))?;
                        }
                        Ok(())
                    })
                })?;
            }
        } else if let Some(values) = font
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
                        widths.insert(index as u32, width, budget)?;
                    }
                }
                Ok(())
            })?;
        }
        Ok(widths)
    }

    fn insert(&mut self, code: u32, width: f64, budget: &Cell<usize>) -> Result<(), PdfError> {
        take_budget(budget, 32, PdfError::StructureLimit("font widths"))?;
        self.entries.insert(code, width);
        Ok(())
    }

    // W contains either a starting CID and an array, or first CID, last CID and width.
    fn cid_widths(&mut self, items: &[Value], budget: &Cell<usize>) -> Result<(), PdfError> {
        let mut fields = items.iter();
        let cid = |item: &Value| {
            item.as_uint()
                .and_then(|n| u16::try_from(n).ok())
                .map(u32::from)
                .ok_or(PdfError::Malformed("invalid CID width index"))
        };
        while let Some(start) = fields.next() {
            let first = cid(start)?;
            let second = fields
                .next()
                .ok_or(PdfError::Malformed("missing CID width"))?;
            if let Value::Array(array) = second {
                for (code, item) in (first..=65535).zip(array) {
                    if let Some(width) = item.as_number() {
                        self.insert(code, width, budget)?;
                    }
                }
            } else {
                let last = cid(second)?;
                let width = fields
                    .next()
                    .and_then(Value::as_number)
                    .ok_or(PdfError::Malformed("missing CID range width"))?;
                for code in first..=last {
                    self.insert(code, width, budget)?;
                }
            }
        }
        Ok(())
    }

    pub fn get(&self, code: u32) -> Option<f64> {
        self.entries.get(&code).copied().or(self.default)
    }

    pub fn measure(&self, code: &[u8], advance: &mut Advance) {
        let value = code.iter().fold(0, |n, &byte| n << 8 | u32::from(byte));
        let width = self.get(value);
        advance.glyphs += 1;
        advance.spaces += usize::from(code == b" ");
        advance.missing |= width.is_none();
        // A provisional advance preserves relative TJ adjustments. Absolute
        // positioning after an unknown advance is handled conservatively.
        advance.units += width.unwrap_or(500.0);
    }
}
