//! Bounded extraction of text-showing operators from PDF pages with classic
//! cross-reference tables. Text follows content-stream order. Image-only pages
//! with external image resources can have empty text. Extraction supports
//! simple fonts with Standard or WinAnsi encoding.

mod content;
mod document;
mod syntax;

use std::collections::BTreeSet;

use thiserror::Error;

use document::Document;

/// Maximum input size.
pub const MAX_PDF_BYTES: usize = 32 * 1024 * 1024;
/// Cumulative byte budget for decoded page content, including raw streams.
pub const MAX_DECODED_BYTES: usize = 8 * 1024 * 1024;
/// Maximum number of distinct pages returned.
pub const MAX_SELECTED_PAGES: usize = 32;

#[derive(Debug, Error)]
pub enum PdfError {
    #[error("invalid page range; use positive page numbers such as 1-3,5")]
    InvalidPageRange,
    #[error("at most {MAX_SELECTED_PAGES} pages can be selected")]
    TooManySelectedPages,
    #[error("PDF exceeds the {MAX_PDF_BYTES}-byte input limit")]
    FileTooLarge,
    #[error("PDF content exceeds the stream byte budget")]
    StreamBudgetExceeded,
    #[error("PDF exceeds the processing limit for {0}")]
    StructureLimit(&'static str),
    #[error("PDF page {requested} is outside the document's {available} pages")]
    PageOutOfBounds { requested: usize, available: usize },
    #[error("encrypted PDF; provide an unencrypted copy")]
    Encrypted,
    #[error("unsupported PDF feature: {0}")]
    Unsupported(&'static str),
    #[error("malformed PDF: invalid FlateDecode stream")]
    FlateDecode(#[source] flate2::DecompressError),
    #[error("malformed PDF: {0}")]
    Malformed(&'static str),
}

/// A nonempty selection of one-based page numbers in document order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageRange(BTreeSet<usize>);

impl PageRange {
    /// Parses a selection such as `1`, `1-5`, or `1,3-4`. Overlaps are merged.
    pub fn parse(input: &str) -> Result<Self, PdfError> {
        if input.len() > 1024 {
            return Err(PdfError::InvalidPageRange);
        }
        let mut pages = BTreeSet::new();
        for part in input.split(',') {
            let (first, last) = part.split_once('-').unwrap_or((part, part));
            let first = page_number(first)?;
            let last = page_number(last)?;
            if first > last {
                return Err(PdfError::InvalidPageRange);
            }
            if last - first >= MAX_SELECTED_PAGES {
                return Err(PdfError::TooManySelectedPages);
            }
            for page in first..=last {
                pages.insert(page);
                if pages.len() > MAX_SELECTED_PAGES {
                    return Err(PdfError::TooManySelectedPages);
                }
            }
        }
        Ok(Self(pages))
    }
}

fn page_number(input: &str) -> Result<usize, PdfError> {
    let input = input.trim();
    if !input.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(PdfError::InvalidPageRange);
    }
    match input.parse() {
        Ok(number) if number != 0 => Ok(number),
        _ => Err(PdfError::InvalidPageRange),
    }
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct PdfPage {
    pub number: usize,
    pub text: String,
}

/// Reads only the requested page-content streams, returning one result per page.
pub fn read_pages(bytes: &[u8], selection: &PageRange) -> Result<Vec<PdfPage>, PdfError> {
    if bytes.len() > MAX_PDF_BYTES {
        return Err(PdfError::FileTooLarge);
    }
    Document::read(bytes)?.extract(selection)
}
