//! Pure freshness (`sha256`), symbol re-resolution, and bounded line window
//! rendering over live UTF-8 workspace file contents.

use sha2::{Digest, Sha256};

use super::{
    FileNomination, NominationOrigin, VerifiedFileResult, MAX_ITEM_EXCERPT_BYTES,
    UNRANGED_FALLBACK_READ_EXCERPT_LIMIT,
};

/// Compute lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Pure freshness & symbol re-resolution over verified live UTF-8 file text.
pub fn extract_verified_file_excerpt(
    display_path: &str,
    content: &str,
    nomination: &FileNomination,
) -> VerifiedFileResult {
    let sha256 = sha256_hex(content.as_bytes());
    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len() as u64;
    if total_lines == 0 {
        return VerifiedFileResult::Stale {
            path: display_path.to_owned(),
            sha256: Some(sha256),
            symbol: nomination.symbol.clone(),
            reason: nomination.reason.clone(),
            detail: "file is empty on disk".to_owned(),
        };
    }

    if let Some(symbol) = nomination.symbol.as_deref() {
        return extract_symbol_excerpt(
            display_path,
            &lines,
            total_lines,
            sha256,
            symbol,
            nomination,
        );
    }

    if let Some(start) = nomination.start_line {
        if start > total_lines {
            return VerifiedFileResult::Stale {
                path: display_path.to_owned(),
                sha256: Some(sha256),
                symbol: None,
                reason: nomination.reason.clone(),
                detail: format!("requested line {start} exceeds {total_lines} lines on disk"),
            };
        }
        let default_end = start.saturating_add(23);
        let end = nomination
            .end_line
            .unwrap_or(default_end)
            .max(start)
            .min(start.saturating_add(39))
            .min(total_lines);
        return excerpt_window(
            display_path,
            &lines,
            (start, end),
            (None, false),
            sha256,
            nomination,
        );
    }

    if nomination.origin == NominationOrigin::FallbackRead
        && content.len() > UNRANGED_FALLBACK_READ_EXCERPT_LIMIT
    {
        return VerifiedFileResult::MetadataOnly {
            path: display_path.to_owned(),
            total_lines,
            byte_len: content.len(),
            sha256,
            reason: nomination.reason.clone(),
        };
    }

    excerpt_window(
        display_path,
        &lines,
        (1, total_lines.min(24)),
        (None, false),
        sha256,
        nomination,
    )
}

fn extract_symbol_excerpt(
    display_path: &str,
    lines: &[&str],
    total_lines: u64,
    sha256: String,
    symbol: &str,
    nomination: &FileNomination,
) -> VerifiedFileResult {
    let Some(sym_line) = locate_symbol_line(lines, symbol, nomination.start_line) else {
        return VerifiedFileResult::Stale {
            path: display_path.to_owned(),
            sha256: Some(sha256),
            symbol: Some(symbol.to_owned()),
            reason: nomination.reason.clone(),
            detail: format!("symbol '{symbol}' not found on disk"),
        };
    };
    let requested_span = match (nomination.start_line, nomination.end_line) {
        (Some(a), Some(b)) if b >= a => (b - a + 1).clamp(6, 36),
        _ => 20,
    };
    let end = sym_line.saturating_add(requested_span - 1).min(total_lines);
    let relocated = match (nomination.start_line, nomination.end_line) {
        (Some(a), Some(b)) => sym_line < a || sym_line > b,
        (Some(a), None) => sym_line != a,
        _ => false,
    };
    excerpt_window(
        display_path,
        lines,
        (sym_line, end),
        (Some(symbol.to_owned()), relocated),
        sha256,
        nomination,
    )
}

fn excerpt_window(
    display_path: &str,
    lines: &[&str],
    (start, end): (u64, u64),
    (symbol, relocated): (Option<String>, bool),
    sha256: String,
    nomination: &FileNomination,
) -> VerifiedFileResult {
    let (numbered, raw) = render_line_window(lines, start, end, MAX_ITEM_EXCERPT_BYTES);
    VerifiedFileResult::Excerpt {
        path: display_path.to_owned(),
        start_line: start,
        end_line: end,
        symbol,
        relocated,
        sha256,
        reason: nomination.reason.clone(),
        numbered_excerpt: numbered,
        raw_excerpt: raw,
    }
}

fn locate_symbol_line(lines: &[&str], symbol: &str, hint: Option<u64>) -> Option<u64> {
    let mut defs = Vec::new();
    let mut mentions = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if !contains_whole_symbol(line, symbol) {
            continue;
        }
        let line_no = (idx + 1) as u64;
        if is_definition_line(line, symbol) {
            defs.push(line_no);
        } else {
            mentions.push(line_no);
        }
    }
    let pool = if !defs.is_empty() { &defs } else { &mentions };
    if pool.is_empty() {
        return None;
    }
    match hint {
        Some(target) => pool
            .iter()
            .copied()
            .min_by_key(|line| line.abs_diff(target)),
        None => pool.first().copied(),
    }
}

fn contains_whole_symbol(line: &str, symbol: &str) -> bool {
    let bytes = line.as_bytes();
    let needle = symbol.as_bytes();
    if needle.is_empty() || needle.len() > bytes.len() {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = line[start..].find(symbol) {
        let abs = start + pos;
        let end = abs + needle.len();
        let left_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_definition_line(line: &str, symbol: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("/*") {
        return false;
    }
    const KEYWORDS: &[&str] = &[
        "fn ",
        "struct ",
        "enum ",
        "trait ",
        "impl ",
        "impl<",
        "type ",
        "const ",
        "static ",
        "mod ",
        "macro_rules! ",
        "def ",
        "class ",
        "function ",
        "interface ",
        "func ",
    ];
    KEYWORDS
        .iter()
        .any(|kw| trimmed.contains(kw) && contains_whole_symbol(trimmed, symbol))
}

fn render_line_window(lines: &[&str], start: u64, end: u64, max_bytes: usize) -> (String, String) {
    let mut numbered = String::new();
    let mut raw = String::new();
    let start_idx = usize::try_from(start.saturating_sub(1)).unwrap_or(0);
    let end_idx = usize::try_from(end).unwrap_or(lines.len()).min(lines.len());
    for (offset, line) in lines[start_idx..end_idx].iter().enumerate() {
        let line_no = start.saturating_add(offset as u64);
        let clipped = truncate_utf8(line, 240);
        let entry = format!("{line_no}: {clipped}\n");
        if numbered.len() + entry.len() > max_bytes {
            if numbered.is_empty() {
                numbered.push_str(truncate_utf8(&entry, max_bytes));
            }
            break;
        }
        numbered.push_str(&entry);
        if !raw.is_empty() {
            raw.push('\n');
        }
        raw.push_str(clipped);
    }
    (numbered, raw)
}

pub fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
