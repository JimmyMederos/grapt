//! Defensive structured nomination parsing (`## Verified References`) and
//! deterministic fallback nomination extraction for opaque provider compactions.

use std::collections::BTreeSet;

use grapt_provider::CodexInputItem;

use super::excerpt::truncate_utf8;
use super::{
    ArtifactNomination, FileNomination, NominationOrigin, ParsedNominations, ReferenceNominations,
    MAX_NOMINATIONS, MAX_SECTION_BYTES, MAX_SECTION_LINES,
};

type FileKey = (String, Option<u64>, Option<u64>, Option<String>);
type ArtifactKey = (Option<String>, Option<String>);

/// Strip and defensively parse the optional `## Verified References` section
/// from a model-written summary. Never fails compaction on omission or syntax
/// errors: malformed or oversized sections yield empty nominations cleanly.
pub fn parse_nominations(summary: &str) -> ParsedNominations {
    let Some((start_byte, end_byte, body)) = find_verified_references_section(summary) else {
        return ParsedNominations {
            cleaned_summary: summary.to_owned(),
            nominations: ReferenceNominations::default(),
        };
    };
    let mut cleaned = String::with_capacity(summary.len());
    cleaned.push_str(summary[..start_byte].trim_end());
    let after = summary[end_byte..].trim_start_matches(['\r', '\n']);
    if !after.is_empty() {
        if !cleaned.is_empty() {
            cleaned.push_str("\n\n");
        }
        cleaned.push_str(after);
    }
    let cleaned_summary = if cleaned.trim().is_empty() {
        summary.trim().to_owned()
    } else {
        cleaned
    };
    let nominations = if body.len() <= MAX_SECTION_BYTES {
        parse_section_body(body)
    } else {
        ReferenceNominations::default()
    };
    ParsedNominations {
        cleaned_summary,
        nominations,
    }
}

fn find_verified_references_section(summary: &str) -> Option<(usize, usize, &str)> {
    let mut offset = 0usize;
    let mut in_fence = false;
    let mut section: Option<(usize, usize, u8)> = None;
    for segment in summary.split_inclusive('\n') {
        let trimmed = segment.trim();
        let fence_line = trimmed.starts_with("```") && !is_inline_fence(trimmed);
        if let Some((start, body_start, level)) = section {
            // Even if a fence inside the section was left unclosed, terminate
            // at the next heading of equal or higher level so subsequent
            // summary sections (e.g. `## Next Action`) are never swallowed.
            if is_terminating_heading(trimmed, level) {
                return Some((start, offset, &summary[body_start..offset]));
            }
            if fence_line {
                in_fence = !in_fence;
            }
        } else if fence_line {
            in_fence = !in_fence;
        } else if !in_fence {
            if let Some(level) = verified_references_heading_level(trimmed) {
                section = Some((offset, offset + segment.len(), level));
            }
        }
        offset += segment.len();
    }
    section.map(|(start, body_start, _)| (start, summary.len(), &summary[body_start..]))
}

fn is_inline_fence(trimmed: &str) -> bool {
    trimmed.len() > 6 && trimmed.starts_with("```") && trimmed.ends_with("```")
}

fn verified_references_heading_level(line: &str) -> Option<u8> {
    let lower = line.to_ascii_lowercase();
    if lower.strip_prefix("### ").map(str::trim) == Some("verified references") {
        return Some(3);
    }
    if lower.strip_prefix("## ").map(str::trim) == Some("verified references") {
        return Some(2);
    }
    None
}

fn is_terminating_heading(trimmed: &str, section_level: u8) -> bool {
    trimmed.starts_with("# ")
        || trimmed.starts_with("## ")
        || (section_level >= 3 && trimmed.starts_with("### "))
}

fn parse_section_body(body: &str) -> ReferenceNominations {
    let stripped = strip_outer_fence(body.trim());
    let mut out = ReferenceNominations::default();
    let mut seen_files = BTreeSet::new();
    let mut seen_artifacts = BTreeSet::new();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(stripped) {
        ingest_json_value(&value, &mut out, &mut seen_files, &mut seen_artifacts);
        return out;
    }
    for raw_line in stripped.lines().take(MAX_SECTION_LINES) {
        if out.len() >= MAX_NOMINATIONS {
            break;
        }
        let line = strip_list_prefix(raw_line.trim());
        if line.is_empty()
            || line.eq_ignore_ascii_case("(none)")
            || line.eq_ignore_ascii_case("none")
            || line.eq_ignore_ascii_case("n/a")
        {
            continue;
        }
        let entry = strip_inline_ticks(strip_outer_fence(line));
        if entry.starts_with('{') {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(entry) {
                ingest_json_value(&value, &mut out, &mut seen_files, &mut seen_artifacts);
            }
            continue;
        }
        parse_compact_line(entry, &mut out, &mut seen_files, &mut seen_artifacts);
    }
    out
}

fn strip_outer_fence(text: &str) -> &str {
    let Some(after_open) = text.strip_prefix("```") else {
        return text;
    };
    if let Some((_, rest)) = after_open.split_once('\n') {
        return rest.trim_end().strip_suffix("```").map_or(rest, str::trim);
    }
    // Handle single-line fenced blocks like ```json {"files":[...]}```
    if let Some(inner) = after_open.strip_suffix("```") {
        let trimmed = inner.trim();
        if let Some((_, rest)) = trimmed.split_once(char::is_whitespace) {
            return rest.trim();
        }
        return trimmed;
    }
    text
}

fn strip_list_prefix(line: &str) -> &str {
    if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
        return rest.trim();
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        if let Some(rest) = line[digits..]
            .strip_prefix(". ")
            .or_else(|| line[digits..].strip_prefix(") "))
        {
            return rest.trim();
        }
    }
    line
}

fn strip_inline_ticks(text: &str) -> &str {
    text.strip_prefix('`')
        .and_then(|s| s.strip_suffix('`'))
        .map_or(text, str::trim)
}

fn ingest_json_value(
    value: &serde_json::Value,
    out: &mut ReferenceNominations,
    seen_files: &mut BTreeSet<FileKey>,
    seen_artifacts: &mut BTreeSet<ArtifactKey>,
) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items.iter().take(MAX_NOMINATIONS * 2) {
                if out.len() >= MAX_NOMINATIONS {
                    break;
                }
                if let Some(obj) = item.as_object() {
                    ingest_json_object(obj, out, seen_files, seen_artifacts);
                }
            }
        }
        serde_json::Value::Object(obj) => {
            if let Some(files) = obj.get("files").and_then(serde_json::Value::as_array) {
                for item in files.iter().take(MAX_NOMINATIONS * 2) {
                    if out.len() >= MAX_NOMINATIONS {
                        break;
                    }
                    if let Some(entry) = item.as_object() {
                        ingest_file_object(entry, out, seen_files);
                    }
                }
            }
            if let Some(artifacts) = obj.get("artifacts").and_then(serde_json::Value::as_array) {
                for item in artifacts.iter().take(MAX_NOMINATIONS * 2) {
                    if out.len() >= MAX_NOMINATIONS {
                        break;
                    }
                    if let Some(entry) = item.as_object() {
                        ingest_artifact_object(entry, out, seen_artifacts);
                    }
                }
            }
            if !obj.contains_key("files") && !obj.contains_key("artifacts") {
                ingest_json_object(obj, out, seen_files, seen_artifacts);
            }
        }
        _ => {}
    }
}

fn ingest_json_object(
    obj: &serde_json::Map<String, serde_json::Value>,
    out: &mut ReferenceNominations,
    seen_files: &mut BTreeSet<FileKey>,
    seen_artifacts: &mut BTreeSet<ArtifactKey>,
) {
    if obj.contains_key("path") || obj.contains_key("file") {
        ingest_file_object(obj, out, seen_files);
    } else if obj.contains_key("artifact_id")
        || obj.contains_key("artifactId")
        || obj.contains_key("artifact")
        || obj.contains_key("call_id")
        || obj.contains_key("callId")
        || obj.contains_key("call")
    {
        ingest_artifact_object(obj, out, seen_artifacts);
    }
}

fn ingest_file_object(
    obj: &serde_json::Map<String, serde_json::Value>,
    out: &mut ReferenceNominations,
    seen_files: &mut BTreeSet<FileKey>,
) {
    if out.len() >= MAX_NOMINATIONS {
        return;
    }
    let Some(path) = obj
        .get("path")
        .or_else(|| obj.get("file"))
        .and_then(serde_json::Value::as_str)
        .and_then(clean_path)
    else {
        return;
    };
    let start_line = obj
        .get("start_line")
        .or_else(|| obj.get("startLine"))
        .and_then(serde_json::Value::as_u64)
        .filter(|n| *n >= 1);
    let end_line = obj
        .get("end_line")
        .or_else(|| obj.get("endLine"))
        .and_then(serde_json::Value::as_u64)
        .filter(|n| *n >= 1);
    let (start_line, end_line) = normalize_range(start_line, end_line);
    let symbol = obj
        .get("symbol")
        .and_then(serde_json::Value::as_str)
        .and_then(clean_symbol);
    let reason = obj
        .get("reason")
        .and_then(serde_json::Value::as_str)
        .and_then(clean_reason);
    let key = (
        normalize_dedup_path(&path),
        start_line,
        end_line,
        symbol.clone(),
    );
    if seen_files.insert(key) {
        out.files.push(FileNomination {
            path,
            start_line,
            end_line,
            symbol,
            reason,
            origin: NominationOrigin::Model,
        });
    }
}

fn ingest_artifact_object(
    obj: &serde_json::Map<String, serde_json::Value>,
    out: &mut ReferenceNominations,
    seen_artifacts: &mut BTreeSet<ArtifactKey>,
) {
    if out.len() >= MAX_NOMINATIONS {
        return;
    }
    let call_id = obj
        .get("call_id")
        .or_else(|| obj.get("callId"))
        .or_else(|| obj.get("call"))
        .and_then(serde_json::Value::as_str)
        .and_then(clean_id);
    let artifact_id = obj
        .get("artifact_id")
        .or_else(|| obj.get("artifactId"))
        .or_else(|| obj.get("artifact"))
        .and_then(serde_json::Value::as_str)
        .and_then(clean_id);
    if call_id.is_none() && artifact_id.is_none() {
        return;
    }
    let reason = obj
        .get("reason")
        .and_then(serde_json::Value::as_str)
        .and_then(clean_reason);
    if seen_artifacts.insert((call_id.clone(), artifact_id.clone())) {
        out.artifacts.push(ArtifactNomination {
            call_id,
            artifact_id,
            reason,
        });
    }
}

fn parse_compact_line(
    line: &str,
    out: &mut ReferenceNominations,
    seen_files: &mut BTreeSet<FileKey>,
    seen_artifacts: &mut BTreeSet<ArtifactKey>,
) {
    let (head, reason) = match line.split_once(" — ").or_else(|| line.split_once(" - ")) {
        Some((h, r)) => (strip_inline_ticks(h.trim()), clean_reason(r)),
        None => (line.trim(), None),
    };
    if let Some(id) = head
        .strip_prefix("artifact:")
        .or_else(|| head.strip_prefix("artifact_id:"))
    {
        if let Some(artifact_id) = clean_id(id.trim()) {
            if seen_artifacts.insert((None, Some(artifact_id.clone()))) {
                out.artifacts.push(ArtifactNomination {
                    call_id: None,
                    artifact_id: Some(artifact_id),
                    reason,
                });
            }
        }
        return;
    }
    if let Some(id) = head
        .strip_prefix("call:")
        .or_else(|| head.strip_prefix("call_id:"))
    {
        if let Some(call_id) = clean_id(id.trim()) {
            if seen_artifacts.insert((Some(call_id.clone()), None)) {
                out.artifacts.push(ArtifactNomination {
                    call_id: Some(call_id),
                    artifact_id: None,
                    reason,
                });
            }
        }
        return;
    }
    let (path_and_range, symbol) = match head.split_once('#') {
        Some((left, sym)) => (left.trim(), clean_symbol(sym.trim())),
        None => (head, None),
    };
    let (raw_path, start_line, end_line) = split_path_and_range(path_and_range);
    // Reject prose sentences (whitespace or trailing period) so ordinary
    // prose bullets never become fake StaleMissing entries.
    if raw_path.bytes().any(|b| b.is_ascii_whitespace()) || raw_path.ends_with('.') {
        return;
    }
    let Some(path) = clean_path(raw_path) else {
        return;
    };
    if start_line.is_none() && symbol.is_none() && !path.contains(['/', '\\', '.']) {
        return;
    }
    let (start_line, end_line) = normalize_range(start_line, end_line);
    let key = (
        normalize_dedup_path(&path),
        start_line,
        end_line,
        symbol.clone(),
    );
    if seen_files.insert(key) {
        out.files.push(FileNomination {
            path,
            start_line,
            end_line,
            symbol,
            reason,
            origin: NominationOrigin::Model,
        });
    }
}

fn split_path_and_range(spec: &str) -> (&str, Option<u64>, Option<u64>) {
    let Some((left, right)) = spec.rsplit_once(':') else {
        return (spec, None, None);
    };
    if left.is_empty() || (left.len() == 1 && left.as_bytes()[0].is_ascii_alphabetic()) {
        return (spec, None, None);
    }
    let range = right.trim_start_matches(['L', 'l']);
    if let Some((a, b)) = range.split_once('-') {
        let b = b.trim_start_matches(['L', 'l']);
        if let (Ok(start), Ok(end)) = (a.parse::<u64>(), b.parse::<u64>()) {
            if start >= 1 && end >= 1 {
                return (left, Some(start), Some(end));
            }
        }
    } else if let Ok(line) = range.parse::<u64>() {
        if line >= 1 {
            return (left, Some(line), Some(line));
        }
    }
    (spec, None, None)
}

fn normalize_range(start: Option<u64>, end: Option<u64>) -> (Option<u64>, Option<u64>) {
    match (start, end) {
        (Some(a), Some(b)) if b < a => (Some(b), Some(a)),
        (None, Some(b)) => (Some(1), Some(b)),
        pair => pair,
    }
}

/// Normalize equivalent path spellings (`./src/a.rs`, `src//a.rs`, `src\a.rs`)
/// for nomination deduplication without resolving symlinks or `..`.
pub(crate) fn normalize_dedup_path(path: &str) -> String {
    let slash = path.replace('\\', "/");
    let mut parts = Vec::new();
    for segment in slash.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        parts.push(segment);
    }
    if slash.starts_with('/') {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

fn clean_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn clean_symbol(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn clean_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\'' | b'`'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn clean_reason(raw: &str) -> Option<String> {
    let single = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.is_empty() {
        return None;
    }
    Some(truncate_utf8(&single, 200).to_owned())
}

/// Deterministically extract references from replaced conversation items for
/// opaque `ProviderBound` compactions (newest first, prioritizing unresolved
/// failures and recent edits ahead of reads).
pub fn extract_fallback_nominations(
    replaced: &[CodexInputItem],
    max_items: usize,
) -> ReferenceNominations {
    let cap = max_items.min(MAX_NOMINATIONS);
    if cap == 0 {
        return ReferenceNominations::default();
    }
    let mut out = ReferenceNominations::default();
    let mut seen_paths = BTreeSet::new();
    let mut seen_calls = BTreeSet::new();
    let mut reads = Vec::new();
    let mut artifact_outputs = Vec::new();

    for item in replaced.iter().rev() {
        if out.len() >= cap {
            break;
        }
        match item {
            CodexInputItem::ToolOutput {
                call,
                output,
                is_error,
            } => {
                let hex_id = extract_hex_artifact_id(output.as_str());
                if *is_error {
                    let call_str = call.as_str().to_owned();
                    if seen_calls.insert(call_str.clone()) {
                        out.artifacts.push(ArtifactNomination {
                            call_id: Some(call_str),
                            artifact_id: hex_id,
                            reason: Some("recent failed tool output".to_owned()),
                        });
                    }
                } else if let Some(art) = hex_id {
                    artifact_outputs.push((call.as_str().to_owned(), art));
                }
            }
            CodexInputItem::ToolCall {
                tool, arguments, ..
            } => classify_tool_call(
                tool.as_str(),
                arguments.as_str(),
                &mut out,
                &mut seen_paths,
                &mut reads,
                cap,
            ),
            CodexInputItem::TextToolCall { tool, input, .. } => classify_tool_call(
                tool.as_str(),
                input.as_str(),
                &mut out,
                &mut seen_paths,
                &mut reads,
                cap,
            ),
            _ => {}
        }
    }

    for nomination in reads {
        if out.len() >= cap {
            break;
        }
        if seen_paths.insert(normalize_dedup_path(&nomination.path)) {
            out.files.push(nomination);
        }
    }
    for (call_id, artifact_id) in artifact_outputs {
        if out.len() >= cap {
            break;
        }
        if seen_calls.insert(call_id.clone()) {
            out.artifacts.push(ArtifactNomination {
                call_id: Some(call_id),
                artifact_id: Some(artifact_id),
                reason: Some("recent tool artifact".to_owned()),
            });
        }
    }
    out
}

fn classify_tool_call(
    tool: &str,
    raw_args: &str,
    out: &mut ReferenceNominations,
    seen_paths: &mut BTreeSet<String>,
    reads: &mut Vec<FileNomination>,
    cap: usize,
) {
    let lower = grapt_types::tool_lens::arguments::recorded_tool(tool).to_ascii_lowercase();
    let is_edit = matches!(
        lower.as_str(),
        "edit" | "write" | "patch" | "apply_patch" | "edit_notebook"
    );
    let is_read = matches!(lower.as_str(), "read" | "read_lines" | "read_notebook");
    if !is_edit && !is_read {
        return;
    }
    if lower == "apply_patch" {
        let patch_text = serde_json::from_str::<serde_json::Value>(raw_args)
            .ok()
            .and_then(|v| v.get("input").and_then(|s| s.as_str()).map(str::to_owned))
            .unwrap_or_else(|| raw_args.to_owned());
        for line in patch_text.lines() {
            if out.len() >= cap {
                break;
            }
            let path = line
                .strip_prefix("*** Update File: ")
                .or_else(|| line.strip_prefix("*** Add File: "))
                .or_else(|| line.strip_prefix("*** Move to: "))
                .and_then(clean_path);
            if let Some(path) = path {
                push_edit(path, out, seen_paths, cap);
            }
        }
        return;
    }
    let Ok(fields) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(raw_args)
    else {
        return;
    };
    let Some(obj) = grapt_types::tool_lens::arguments::recorded_arguments(
        None,
        tool,
        fields,
        serde_json::Value::as_u64,
    ) else {
        return;
    };
    let path = obj
        .get("path")
        .and_then(serde_json::Value::as_str)
        .and_then(clean_path);
    if is_edit {
        if let Some(path) = path {
            push_edit(path, out, seen_paths, cap);
        } else if let Some(ops) = obj.get("operations").and_then(serde_json::Value::as_array) {
            for op in ops {
                if out.len() >= cap {
                    break;
                }
                let target = op
                    .get("path")
                    .or_else(|| op.get("to"))
                    .and_then(serde_json::Value::as_str)
                    .and_then(clean_path);
                if let Some(path) = target {
                    push_edit(path, out, seen_paths, cap);
                }
            }
        }
    } else if let Some(path) = path {
        let start = obj
            .get("start_line")
            .or_else(|| obj.get("offset"))
            .and_then(serde_json::Value::as_u64)
            .filter(|n| *n >= 1);
        let limit = obj
            .get("line_count")
            .or_else(|| obj.get("limit"))
            .and_then(serde_json::Value::as_u64)
            .filter(|n| *n >= 1);
        let (start_line, end_line) = match (start, limit) {
            (Some(s), Some(l)) => (Some(s), Some(s.saturating_add(l.saturating_sub(1)))),
            (None, Some(l)) => (Some(1), Some(l)),
            (Some(s), None) => (Some(s), Some(s.saturating_add(23))),
            (None, None) => (None, None),
        };
        reads.push(FileNomination {
            path,
            start_line,
            end_line,
            symbol: None,
            reason: Some("recently read file".to_owned()),
            origin: NominationOrigin::FallbackRead,
        });
    }
}

fn push_edit(
    path: String,
    out: &mut ReferenceNominations,
    seen_paths: &mut BTreeSet<String>,
    cap: usize,
) {
    if out.len() < cap && seen_paths.insert(normalize_dedup_path(&path)) {
        out.files.push(FileNomination {
            path,
            start_line: None,
            end_line: None,
            symbol: None,
            reason: Some("recently edited file".to_owned()),
            origin: NominationOrigin::FallbackEdit,
        });
    }
}

/// Extract a real 64-hex `ArtifactId` referenced inside a bounded tool output
/// receipt (e.g., `"artifact": "<64-hex>"` or `artifact <64-hex>`).
fn extract_hex_artifact_id(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index + 64 <= bytes.len() {
        let prev_ok = index == 0 || !bytes[index - 1].is_ascii_alphanumeric();
        if prev_ok && bytes[index..index + 64].iter().all(u8::is_ascii_hexdigit) {
            let next_ok = index + 64 == bytes.len() || !bytes[index + 64].is_ascii_alphanumeric();
            if next_ok {
                let candidate = &text[index..index + 64];
                if candidate.bytes().all(|b| !b.is_ascii_uppercase()) {
                    return Some(candidate.to_owned());
                }
            }
        }
        index += 1;
    }
    None
}
