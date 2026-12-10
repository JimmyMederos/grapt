//! Bounded project memory identities, bounds, and snippet extraction.

use std::fmt;

/// Canonical stem for the per-workspace index file (`MEMORY.md`).
pub const MEMORY_INDEX_NAME: &str = "MEMORY";
/// Maximum byte length of one memory file (`MEMORY.md` or `<slug>.md`).
pub const MAX_FILE_BYTES: usize = 16 * 1024;
/// Maximum line count of the index file (`MEMORY.md`).
pub const MAX_INDEX_LINES: usize = 200;
/// Maximum number of topic files (`<slug>.md`) per workspace.
pub const MAX_TOPIC_FILES: usize = 64;
/// Maximum total bytes across all memory files in one workspace.
pub const MAX_WORKSPACE_BYTES: usize = 256 * 1024;
/// Maximum number of hits returned by one memory/recall search.
pub const MAX_SEARCH_HITS: usize = 20;
/// Maximum total serialized output bytes returned by one search.
pub const MAX_SEARCH_OUTPUT_BYTES: usize = 8 * 1024;
/// Maximum query byte length for memory/recall search.
pub const MAX_QUERY_BYTES: usize = 256;
/// Maximum snippet byte length for one search hit.
pub const MAX_SNIPPET_BYTES: usize = 240;

const MAX_SLUG_BYTES: usize = 64;

const WINDOWS_RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryNameError {
    Empty,
    TooLong,
    InvalidSyntax,
    ReservedName,
    MissingExtension,
}

impl fmt::Display for MemoryNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("memory name must not be empty"),
            Self::TooLong => f.write_str("memory name must be at most 64 ASCII characters"),
            Self::InvalidSyntax => {
                f.write_str("memory name must be MEMORY or match ^[a-z0-9][a-z0-9_-]{0,63}$")
            }
            Self::ReservedName => f.write_str("memory name uses a reserved device or index name"),
            Self::MissingExtension => f.write_str("memory filename must end with .md"),
        }
    }
}

impl std::error::Error for MemoryNameError {}

/// Validated memory entry name (`MEMORY` or lowercase topic slug).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MemoryName(String);

impl MemoryName {
    pub fn parse(raw: &str) -> Result<Self, MemoryNameError> {
        if raw.is_empty() {
            return Err(MemoryNameError::Empty);
        }
        if raw == MEMORY_INDEX_NAME {
            return Ok(Self(raw.to_owned()));
        }
        if raw.len() > MAX_SLUG_BYTES {
            return Err(MemoryNameError::TooLong);
        }
        let bytes = raw.as_bytes();
        if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
            return Err(MemoryNameError::InvalidSyntax);
        }
        if !bytes[1..]
            .iter()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
        {
            return Err(MemoryNameError::InvalidSyntax);
        }
        if raw == "memory" || WINDOWS_RESERVED.contains(&raw) {
            return Err(MemoryNameError::ReservedName);
        }
        Ok(Self(raw.to_owned()))
    }

    pub fn parse_file_name(file_name: &str) -> Result<Self, MemoryNameError> {
        let stem = file_name
            .strip_suffix(".md")
            .ok_or(MemoryNameError::MissingExtension)?;
        Self::parse(stem)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn file_name(&self) -> String {
        format!("{}.md", self.0)
    }

    pub fn is_index(&self) -> bool {
        self.0 == MEMORY_INDEX_NAME
    }
}

impl fmt::Display for MemoryName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Normalize a canonical workspace path before hashing it into a bucket key.
pub fn workspace_canonical_key(canonical: &str) -> String {
    let mut key = crate::path::comparison_key(canonical);
    while key.len() > 1 && key.ends_with('/') {
        let bytes = key.as_bytes();
        if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            break;
        }
        key.pop();
    }
    key
}

/// Validate and trim a search query.
pub fn validate_query(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_QUERY_BYTES || trimmed.contains('\0') {
        return None;
    }
    Some(trimmed)
}

/// Extract a bounded, single-line UTF-8 snippet from the first line matching `query`
/// (case-insensitive), clamping cleanly on character boundaries.
pub fn extract_snippet(text: &str, query: &str, max_bytes: usize) -> Option<String> {
    let needle = validate_query(query)?.to_lowercase();
    for line in text.lines() {
        let lowered = line.to_lowercase();
        let Some(match_byte) = lowered.find(&needle) else {
            continue;
        };
        let sanitized: String = line
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        let trimmed = sanitized.trim();
        if trimmed.len() <= max_bytes {
            return Some(trimmed.to_owned());
        }
        let match_chars = lowered[..match_byte].chars().count();
        return Some(bounded_window(trimmed, match_chars, max_bytes));
    }
    None
}

fn bounded_window(text: &str, focus_char: usize, max_bytes: usize) -> String {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    if chars.is_empty() || max_bytes == 0 {
        return String::new();
    }
    let lead_chars = (max_bytes / 4).min(48);
    let start_idx = focus_char.min(chars.len() - 1).saturating_sub(lead_chars);
    let start_byte = chars[start_idx].0;
    let slice = &text[start_byte..];
    let mut end = slice.len().min(max_bytes);
    while end > 0 && !slice.is_char_boundary(end) {
        end -= 1;
    }
    slice[..end].trim().to_owned()
}
