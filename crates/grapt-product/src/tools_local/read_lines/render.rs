//! Numbered source presentation.
//! Copyright 2025 OpenAI.
//! Apache-2.0; Modified by Grapt: retain lossless Unicode pagination,
//! one file identity header, scoped instructions, and structured opt-in.
use super::SourcePageError;
use crate::tools_local::search::OUTPUT_BYTES;

/// Encode a bounded compact or structured source page, including attached scoped metadata.
pub(crate) fn encode_page(
    page: &serde_json::Value,
    structured: bool,
    start_line: u64,
    start_column: u64,
) -> Result<Vec<u8>, SourcePageError> {
    if structured {
        let bytes = serde_json::to_vec(page)?;
        if bytes.len() > OUTPUT_BYTES {
            return Err(SourcePageError::OutputBound);
        }
        return Ok(bytes);
    }
    let mut text = format!(
        "File: {} | sha256: {} | total_lines: {} | start_line: {start_line} start_column: {start_column}\n",
        page["path"],
        page["sha256"].as_str().ok_or(SourcePageError::HashAbsentOrInvalid)?,
        page["totalLines"],
    );
    for row in page["lines"]
        .as_array()
        .ok_or(SourcePageError::RowsAbsentOrInvalid)?
    {
        text.push_str(&format!(
            "{}→{}\n",
            row["line"],
            row["text"]
                .as_str()
                .ok_or(SourcePageError::TextAbsentOrInvalid)?,
        ));
    }
    if let Some(line) = page["nextLine"].as_u64() {
        let column = page["nextColumn"]
            .as_u64()
            .ok_or(SourcePageError::ColumnAbsentOrInvalid)?;
        text.push_str(&format!(
            "[continue: start_line={line} start_column={column}]\n"
        ));
    } else {
        text.push_str("[end of file]\n");
    }
    // Preserve the existing instruction text, precedence and incomplete notices,
    // including the fallback for instructions that do not fit in the page.
    if page.get("scopedInstructions").is_some() {
        let mut instructions = serde_json::Map::new();
        for key in ["scopedInstructions", "scopedPrecedence", "scopedIncomplete"] {
            if let Some(value) = page.get(key) {
                instructions.insert(key.into(), value.clone());
            }
        }
        text.push_str("[scoped instructions]\n");
        text.push_str(&serde_json::Value::Object(instructions).to_string());
        text.push('\n');
    }
    if text.len() > OUTPUT_BYTES {
        return Err(SourcePageError::CompactOutputBound);
    }
    Ok(text.into_bytes())
}
