//! Lossless, bounded UTF-8 source pages over application-authorized file paths.

use std::path::Path;

use super::filesystem::{is_link, read_bounded_typed, reject_links_typed};
use super::search::OUTPUT_BYTES;
use super::FILE_EFFECT_MAX_BYTES;

mod render;
pub(crate) use render::encode_page;

#[cfg(test)]
mod tests;

/// Row budget per page; the rest carries metadata and scoped instructions.
const PAGE_BYTES: usize = OUTPUT_BYTES * 3 / 4;

/// Build one page of an application-authorized file.
///
/// Coordinates are 1-based. This reader refuses zero itself rather than
/// leaving the bound to the caller: `start_line` and `start_column` are
/// decremented below, which an unchecked zero would underflow.
pub(crate) fn page(
    root: &Path,
    path: &Path,
    start_line: u64,
    start_column: u64,
    line_count: u64,
) -> Result<serde_json::Value, SourcePageError> {
    if start_line == 0 || start_column == 0 {
        return Err(SourcePageError::ZeroStartCoordinate);
    }
    let relative = path
        .strip_prefix(root)
        .map_err(|_| SourcePageError::PathEscapes)?;
    reject_links_typed(root, relative)?;
    let metadata = std::fs::symlink_metadata(path).map_err(SourcePageError::Metadata)?;
    if !metadata.is_file() || is_link(&metadata) {
        return Err(SourcePageError::NonregularOrLinkedFile);
    }
    if metadata.len() > FILE_EFFECT_MAX_BYTES {
        return Err(SourcePageError::FileByteBound);
    }
    let bytes =
        read_bounded_typed(path, FILE_EFFECT_MAX_BYTES).map_err(SourcePageError::Contents)?;
    if bytes.len() as u64 > FILE_EFFECT_MAX_BYTES {
        return Err(SourcePageError::FileByteBound);
    }
    let text = std::str::from_utf8(&bytes).map_err(SourcePageError::Utf8)?;
    if text.contains('\0') {
        return Err(SourcePageError::BinaryNul);
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let total_lines =
        u64::try_from(lines.len()).map_err(|_| SourcePageError::LineCountExceedsU64)?;
    let start_index =
        usize::try_from(start_line - 1).map_err(|_| SourcePageError::StartExceedsUsize)?;
    let count = usize::try_from(line_count).map_err(|_| SourcePageError::LineCountExceedsUsize)?;
    let mut end_index = start_index.saturating_add(count).min(lines.len());
    let mut rows = Vec::new();
    let mut offset = 0_usize;
    let mut rendered = 0_usize;
    let mut next_column = None;
    for (index, line) in lines.iter().enumerate() {
        if index >= end_index {
            break;
        }
        let end = offset + line.len();
        if index >= start_index {
            let text = line.trim_end_matches(['\n', '\r']);
            let column = if index == start_index {
                start_column
            } else {
                1
            };
            let start = column_byte(text, column)?;
            let text = &text[start..];
            let row = serde_json::json!({
                "line":index + 1,
                "byteStart":offset + start,
                "byteEnd":end,
                "text":text,
            });
            let size = row.to_string().len() + 1;
            if rendered + size > PAGE_BYTES {
                // Keep ordinary rows whole. A first row that cannot fit is
                // split at a Unicode boundary, with a cursor in the same line.
                if rows.is_empty() {
                    let (prefix, characters) = line_prefix(index + 1, offset + start, text)?;
                    rows.push(prefix);
                    next_column = Some(column + characters);
                }
                end_index = index;
                break;
            }
            rendered += size;
            rows.push(row);
        }
        offset = end;
    }
    let next_line = if end_index < lines.len() {
        Some(end_index + 1)
    } else {
        None
    };
    let output = serde_json::json!({
        "path":relative.to_str().ok_or(SourcePageError::PathNotUtf8)?.replace('\\', "/"),
        "lines":rows,
        "sha256":ring::digest::digest(&ring::digest::SHA256, &bytes)
            .as_ref().iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
        "totalLines":total_lines,
        "nextLine":next_line,
        "nextColumn":next_line.map(|_| next_column.unwrap_or(1)),
        "complete":next_line.is_none(),
    });
    Ok(output)
}

/// Convert a character column to a byte boundary without interpreting a UTF-8
/// continuation byte as a column. One-past-end is a valid empty suffix.
fn column_byte(text: &str, column: u64) -> Result<usize, SourcePageError> {
    let skip = usize::try_from(column - 1).map_err(|_| SourcePageError::ColumnExceedsUsize)?;
    let mut characters = text.char_indices();
    for _ in 0..skip {
        if characters.next().is_none() {
            return Err(SourcePageError::ColumnPastEnd);
        }
    }
    Ok(characters.next().map_or(text.len(), |(byte, _)| byte))
}

/// Find the largest first-line prefix whose serialized row fits. Escaped
/// quotes/control characters count toward the bound, not just source bytes.
fn line_prefix(
    number: usize,
    offset: usize,
    text: &str,
) -> Result<(serde_json::Value, u64), SourcePageError> {
    let row = |end| {
        serde_json::json!({
            "line":number, "byteStart":offset, "byteEnd":offset + end, "text":&text[..end],
        })
    };
    let mut low = 0;
    // A partial row must leave source characters for its continuation, even
    // when excluding the newline shortens the serialized byteEnd by a digit.
    let mut high = text.char_indices().next_back().map_or(0, |(byte, _)| byte);
    while low < high {
        let mut end = low + (high - low).div_ceil(2);
        while !text.is_char_boundary(end) {
            end += 1;
        }
        if row(end).to_string().len() < PAGE_BYTES {
            low = end;
        } else {
            high = end - 1;
            while !text.is_char_boundary(high) {
                high -= 1;
            }
        }
    }
    if low == 0 {
        return Err(SourcePageError::CharacterCannotFit);
    }
    let characters = u64::try_from(text[..low].chars().count())
        .map_err(|_| SourcePageError::ColumnCountExceedsU64)?;
    Ok((row(low), characters))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SourcePageError {
    #[error("read_lines requires 1-based start coordinates")]
    ZeroStartCoordinate,
    #[error("read_lines path escaped workspace")]
    PathEscapes,
    #[error("read_lines requires a regular file without linked components")]
    NonregularOrLinkedFile,
    #[error("read_lines file byte bound exceeded")]
    FileByteBound,
    #[error("read_lines refuses binary NUL content")]
    BinaryNul,
    #[error("read_lines count exceeded u64")]
    LineCountExceedsU64,
    #[error("read_lines start exceeds usize")]
    StartExceedsUsize,
    #[error("read_lines count exceeds usize")]
    LineCountExceedsUsize,
    #[error("read_lines path is not UTF-8")]
    PathNotUtf8,
    #[error("read_lines column exceeds usize")]
    ColumnExceedsUsize,
    #[error("read_lines start_column is past the end of the selected line")]
    ColumnPastEnd,
    #[error("read_lines page cannot hold one source character")]
    CharacterCannotFit,
    #[error("read_lines column count exceeds u64")]
    ColumnCountExceedsU64,
    #[error("coding output byte bound exceeded")]
    OutputBound,
    #[error("read_lines hash absent")]
    HashAbsentOrInvalid,
    #[error("read_lines rows absent")]
    RowsAbsentOrInvalid,
    #[error("read_lines text absent")]
    TextAbsentOrInvalid,
    #[error("read_lines column absent")]
    ColumnAbsentOrInvalid,
    #[error("read_lines compact output bound exceeded")]
    CompactOutputBound,
    #[error("read_lines metadata unavailable: {0}")]
    Metadata(#[source] std::io::Error),
    #[error("read_lines unavailable: {0}")]
    Contents(#[source] super::filesystem::BoundedReadError),
    #[error("{0}")]
    PathWalk(#[from] super::filesystem::PathWalkError),
    #[error("read_lines content is not UTF-8 at byte {}", .0.valid_up_to())]
    Utf8(#[source] std::str::Utf8Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
}
