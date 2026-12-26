//! Pure freshness (`sha256`), strict symbol declaration re-resolution, and
//! bounded line-window rendering over live UTF-8 workspace file contents.

use sha2::{Digest, Sha256};

use super::{
    FileNomination, NominationOrigin, VerifiedFileResult, MAX_ITEM_EXCERPT_BYTES,
    UNRANGED_FALLBACK_READ_EXCERPT_LIMIT,
};

const MAX_LINE_BYTES: usize = 240;
const LINE_CLIP_MARKER: &str = "... [line clipped]";
const EXCERPT_TRUNCATED_MARKER: &str = "... [excerpt truncated]\n";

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
            (None, false, true),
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
        (None, false, true),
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
    let Some(sym_line) = locate_symbol_declaration(lines, symbol, nomination.start_line) else {
        return VerifiedFileResult::Stale {
            path: display_path.to_owned(),
            sha256: Some(sha256),
            symbol: Some(symbol.to_owned()),
            reason: nomination.reason.clone(),
            detail: format!("symbol declaration '{symbol}' not unambiguously found on disk"),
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
        (Some(symbol.to_owned()), relocated, false),
        sha256,
        nomination,
    )
}

fn excerpt_window(
    display_path: &str,
    lines: &[&str],
    (start, end): (u64, u64),
    (symbol, relocated, uncompared): (Option<String>, bool, bool),
    sha256: String,
    nomination: &FileNomination,
) -> VerifiedFileResult {
    let (numbered, raw, actual_end, truncated) =
        render_line_window(lines, start, end, MAX_ITEM_EXCERPT_BYTES);
    VerifiedFileResult::Excerpt {
        path: display_path.to_owned(),
        start_line: start,
        end_line: actual_end,
        symbol,
        relocated,
        uncompared,
        truncated,
        sha256,
        reason: nomination.reason.clone(),
        numbered_excerpt: numbered,
        raw_excerpt: raw,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeclKind {
    Primary,
    Impl,
}

/// Locate an unambiguous declaration line for `symbol`. Call-site mentions
/// (such as `fn caller() { target() }`) never match, primary declarations
/// (`struct`, `enum`, `trait`, `fn`, etc.) take precedence over `impl` blocks,
/// and multiple ambiguous declarations without a unique closest hint return
/// `None` (stale).
fn locate_symbol_declaration(lines: &[&str], symbol: &str, hint: Option<u64>) -> Option<u64> {
    let mut primary = Vec::new();
    let mut impls = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        match declaration_kind(line, symbol) {
            Some(DeclKind::Primary) => primary.push((idx + 1) as u64),
            Some(DeclKind::Impl) => impls.push((idx + 1) as u64),
            None => {}
        }
    }
    let defs = if primary.is_empty() { &impls } else { &primary };
    match defs.as_slice() {
        [] => None,
        [only] => Some(*only),
        many => {
            let target = hint?;
            let min_dist = many.iter().map(|line| line.abs_diff(target)).min()?;
            let mut closest = many
                .iter()
                .copied()
                .filter(|line| line.abs_diff(target) == min_dist);
            let first = closest.next()?;
            closest.next().is_none().then_some(first)
        }
    }
}

/// True when `line` declares `symbol` directly after a declaration keyword
/// (never matching a mere mention inside another function's body).
#[cfg(test)]
pub(crate) fn declares_symbol(line: &str, symbol: &str) -> bool {
    declaration_kind(line, symbol).is_some()
}

fn declaration_kind(line: &str, symbol: &str) -> Option<DeclKind> {
    let trimmed = line.trim_start();
    if trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with('#')
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
    {
        return None;
    }
    if let Some(after_impl) = leading_impl_remainder(trimmed) {
        let header_end = after_impl.find(['{', ';']).unwrap_or(after_impl.len());
        let rest = skip_angle_generics(after_impl[..header_end].trim_start()).trim_start();
        if leading_identifier(rest) == Some(symbol) {
            return Some(DeclKind::Impl);
        }
        if let Some((_, for_rest)) = rest.split_once(" for ") {
            if leading_identifier(for_rest.trim_start()) == Some(symbol) {
                return Some(DeclKind::Impl);
            }
        }
        return None;
    }
    if let Some(after_func) = keyword_remainder(trimmed, "func") {
        let mut rest = after_func.trim_start();
        if let Some(after_recv) = rest.strip_prefix('(') {
            if let Some((_, tail)) = after_recv.split_once(')') {
                rest = tail.trim_start();
            }
        }
        return (leading_identifier(rest) == Some(symbol)).then_some(DeclKind::Primary);
    }
    const DECL_KEYWORDS: &[&str] = &[
        "fn",
        "struct",
        "enum",
        "trait",
        "type",
        "const",
        "static",
        "mod",
        "macro_rules!",
        "def",
        "class",
        "function",
        "interface",
    ];
    for kw in DECL_KEYWORDS {
        if let Some(rest) = keyword_remainder(trimmed, kw) {
            if leading_identifier(rest.trim_start()) == Some(symbol) {
                return Some(DeclKind::Primary);
            }
        }
    }
    None
}

/// Match `impl` ONLY when it is the leading declaration keyword (after optional
/// `unsafe` / `default` modifiers), never matching `impl Trait` in function
/// arguments or return types.
fn leading_impl_remainder(trimmed: &str) -> Option<&str> {
    let mut rest = trimmed;
    loop {
        if let Some(after) =
            strip_leading_keyword(rest, "unsafe").or_else(|| strip_leading_keyword(rest, "default"))
        {
            rest = after.trim_start();
            continue;
        }
        break;
    }
    let after_impl = rest.strip_prefix("impl")?;
    let right_ok = after_impl
        .chars()
        .next()
        .is_some_and(|c| c.is_whitespace() || c == '<');
    right_ok.then_some(after_impl)
}

fn strip_leading_keyword<'a>(text: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(keyword)?;
    rest.chars()
        .next()
        .is_some_and(char::is_whitespace)
        .then_some(rest)
}

/// Find `keyword` as a standalone token in the declaration header (before any
/// `{`, `(`, `=`, or `;`) and return the slice immediately following it.
fn keyword_remainder<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let header_end = line.find(['{', ';']).unwrap_or(line.len());
    let header = &line[..header_end];
    let mut start = 0usize;
    while let Some(pos) = header[start..].find(keyword) {
        let abs = start + pos;
        let end = abs + keyword.len();
        let left_ok = header[..abs]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let right_ok = header[end..]
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || (keyword == "impl" && c == '<'));
        if left_ok && right_ok {
            return Some(&header[end..]);
        }
        start = abs + header[abs..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn skip_angle_generics(text: &str) -> &str {
    if !text.starts_with('<') {
        return text;
    }
    let mut depth = 0usize;
    for (idx, ch) in text.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return &text[idx + 1..];
                }
            }
            _ => {}
        }
    }
    text
}

fn leading_identifier(text: &str) -> Option<&str> {
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        if is_ident_char(ch) {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    (end > 0).then_some(&text[..end])
}

/// Whole-symbol check safe for arbitrary UTF-8 (never slices inside a multi-byte char).
#[cfg(test)]
pub(crate) fn contains_whole_symbol(line: &str, symbol: &str) -> bool {
    if symbol.is_empty() || symbol.len() > line.len() {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = line[start..].find(symbol) {
        let abs = start + pos;
        let end = abs + symbol.len();
        let left_ok = line[..abs]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let right_ok = line[end..].chars().next().is_none_or(|c| !is_ident_char(c));
        if left_ok && right_ok {
            return true;
        }
        start = abs + line[abs..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn render_line_window(
    lines: &[&str],
    start: u64,
    end: u64,
    max_bytes: usize,
) -> (String, String, u64, bool) {
    let mut numbered = String::new();
    let mut raw = String::new();
    let mut actual_end = start;
    let mut truncated = false;
    let start_idx = usize::try_from(start.saturating_sub(1)).unwrap_or(0);
    let end_idx = usize::try_from(end).unwrap_or(lines.len()).min(lines.len());
    let reserve = EXCERPT_TRUNCATED_MARKER.len();
    for (offset, line) in lines[start_idx..end_idx].iter().enumerate() {
        let line_no = start.saturating_add(offset as u64);
        let (clipped, line_clipped) = clip_line(line);
        let entry = format!("{line_no}: {clipped}\n");
        let remaining_after = end_idx.saturating_sub(start_idx + offset + 1);
        let need_room = entry.len() + if remaining_after > 0 { reserve } else { 0 };
        if numbered.len() + need_room > max_bytes {
            if numbered.is_empty() {
                let budget = max_bytes.saturating_sub(reserve + 1);
                let head = truncate_utf8(&entry, budget).trim_end_matches('\n');
                numbered.push_str(head);
                numbered.push('\n');
                actual_end = line_no;
            }
            truncated = true;
            break;
        }
        numbered.push_str(&entry);
        if !raw.is_empty() {
            raw.push('\n');
        }
        raw.push_str(if line_clipped { line } else { &clipped });
        actual_end = line_no;
    }
    if truncated && numbered.len() + reserve <= max_bytes {
        numbered.push_str(EXCERPT_TRUNCATED_MARKER);
    }
    (numbered, raw, actual_end, truncated)
}

fn clip_line(line: &str) -> (String, bool) {
    if line.len() <= MAX_LINE_BYTES {
        return (line.to_owned(), false);
    }
    let keep = MAX_LINE_BYTES.saturating_sub(LINE_CLIP_MARKER.len());
    let prefix = truncate_utf8(line, keep);
    (format!("{prefix}{LINE_CLIP_MARKER}"), true)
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
