//! Bounded text extraction in page content order. Image data is not OCRed.
//! Page streams, fonts and forms share a decoding budget separate from the page tree.

mod cipher;
mod cmap;
mod content;
mod document;
mod filters;
mod font;
mod layout;
mod objects;
mod security;
mod syntax;
mod widths;
mod xref;

use std::collections::BTreeSet;

use thiserror::Error;

use objects::Document;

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
pub struct PageRange {
    pages: BTreeSet<usize>,
    starts: BTreeSet<usize>,
}

impl PageRange {
    /// Parses a selection such as `1`, `1-5`, or `1,3-4`. Overlaps are merged.
    pub fn parse(input: &str) -> Result<Self, PdfError> {
        if input.len() > 1024 {
            return Err(PdfError::InvalidPageRange);
        }
        let mut pages = BTreeSet::new();
        let mut starts = BTreeSet::new();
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
            starts.insert(first);
            for page in first..=last {
                pages.insert(page);
                if pages.len() > MAX_SELECTED_PAGES {
                    return Err(PdfError::TooManySelectedPages);
                }
            }
        }
        Ok(Self { pages, starts })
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

/// The readable pages and failures for other requested pages, in document order.
#[derive(Debug)]
pub struct PageReport {
    /// Total pages when the end of a requested interval exceeded the document.
    pub clamped_to: Option<usize>,
    pub pages: Vec<PdfPage>,
    pub unreadable: Vec<(usize, PdfError)>,
    /// Recoverable text mapping issues on readable pages.
    pub warnings: Vec<(usize, String)>,
}

/// Return every requested page or an error. Callers able to display partial
/// results and clamping notices can use [read_page_report] instead.
pub fn read_pages(bytes: &[u8], selection: &PageRange) -> Result<Vec<PdfPage>, PdfError> {
    read_page_report(bytes, selection)?.into_pages()
}

impl PageReport {
    /// Require a complete selection for consumers with a fixed page-array contract.
    pub fn into_pages(self) -> Result<Vec<PdfPage>, PdfError> {
        if let Some((_, error)) = self.unreadable.into_iter().next() {
            return Err(error);
        }
        if let Some(available) = self.clamped_to {
            return Err(PdfError::PageOutOfBounds {
                requested: available + 1,
                available,
            });
        }
        Ok(self.pages)
    }
}

/// Recover independent pages, retaining the original error if none can be read.
pub fn read_page_report(bytes: &[u8], selection: &PageRange) -> Result<PageReport, PdfError> {
    if bytes.len() > MAX_PDF_BYTES {
        return Err(PdfError::FileTooLarge);
    }
    Document::read(bytes)?.extract(selection)
}
