//! Pure path normalization, symlink screening, artifact text reading, and
//! SHA-256 extraction helpers for [`super::WorkingState`].

use std::path::{Component, Path, PathBuf};

use grapt_store::artifact::{ArtifactStore, FilesystemArtifactStore, ReadBudget};
use grapt_types::{ArtifactRef, CaptureDisposition};
use ring::digest::{digest, SHA256};

const MAX_WORKING_STATE_ARTIFACT_BYTES: usize = 256 * 1024;
const HOOK_ANNOTATION_SEPARATOR: &str = "\n\n[Lifecycle hook annotations]\n";

/// Compute lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    digest(&SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Normalize an existing or lexical filesystem path into a stable cross-platform
/// map key shared by [`super::WorkingState`] projection and tool awareness.
pub fn canonical_path_key(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path));
    normalize_path_string(&resolved.to_string_lossy())
}

/// Resolve a historical tool path argument relative to `workspace_root`,
/// skipping any path that currently resolves through a symlink so a repointed
/// symlink cannot attach an old hash to a different target file.
pub(super) fn canonicalize_workspace_path(workspace_root: &Path, raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let path = Path::new(raw);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    };
    if path_has_symlink(workspace_root, &joined) {
        return None;
    }
    Some(canonical_path_key(&joined))
}

fn path_has_symlink(workspace_root: &Path, target: &Path) -> bool {
    if std::fs::symlink_metadata(target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return true;
    }
    let normalized_root = lexical_normalize(workspace_root);
    let normalized_target = lexical_normalize(target);
    let Ok(relative) = normalized_target.strip_prefix(&normalized_root) else {
        return false;
    };
    let mut cursor = workspace_root.to_path_buf();
    for component in relative.components() {
        if let Component::Normal(segment) = component {
            cursor.push(segment);
            if std::fs::symlink_metadata(&cursor).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return true;
            }
        }
    }
    false
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn normalize_path_string(raw: &str) -> String {
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{unc}")
    } else if let Some(local) = raw.strip_prefix(r"\\?\") {
        local.to_owned()
    } else {
        raw.to_owned()
    };
    let forward = stripped.replace('\\', "/");
    if cfg!(windows) {
        forward.to_ascii_lowercase()
    } else {
        forward
    }
}

pub(super) fn read_args_json(
    artifacts: &FilesystemArtifactStore,
    event: &super::SettledEvent,
) -> Option<serde_json::Value> {
    let (reference, disposition) = event.payload.as_ref()?;
    let text = read_bounded_text(artifacts, reference, *disposition)?;
    crate::call_repair::recorded_arguments(event.pin, &event.tool, &text)
        .map(serde_json::Value::Object)
}

pub(super) fn read_bounded_text(
    artifacts: &FilesystemArtifactStore,
    reference: &ArtifactRef,
    disposition: CaptureDisposition,
) -> Option<String> {
    if !disposition.is_complete() || reference.length() > MAX_WORKING_STATE_ARTIFACT_BYTES as u64 {
        return None;
    }
    let budget = ReadBudget::new(64 * 1024)?;
    let mut bytes = Vec::with_capacity(usize::try_from(reference.length()).ok()?);
    let mut offset = 0u64;
    loop {
        let page = artifacts.fetch(reference, offset, budget).ok()?;
        if bytes.len().saturating_add(page.bytes().len()) > MAX_WORKING_STATE_ARTIFACT_BYTES {
            return None;
        }
        bytes.extend_from_slice(page.bytes());
        match page.next_offset() {
            Some(next) if next > offset => offset = next,
            None => break,
            _ => return None,
        }
    }
    String::from_utf8(bytes).ok()
}

pub(super) fn extract_canonical_path(
    args: &serde_json::Value,
    workspace_root: &Path,
) -> Option<String> {
    let raw = args.get("path").and_then(serde_json::Value::as_str)?;
    canonicalize_workspace_path(workspace_root, raw)
}

pub(super) fn arg_u64(args: &serde_json::Value, key: &str) -> Option<u64> {
    args.get(key).and_then(serde_json::Value::as_u64)
}

fn is_hex_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn strip_leading_stale_note(text: &str) -> &str {
    if text.starts_with("[Note: ") {
        if let Some((_, rest)) = text.split_once('\n') {
            return rest;
        }
    }
    text
}

pub(super) fn read_was_rewritten(text: &str) -> bool {
    if !text.contains(super::REWRITTEN_READ_NOTE) {
        return false;
    }
    let notes = match text.rsplit_once(HOOK_ANNOTATION_SEPARATOR) {
        Some((_, notes)) => serde_json::from_str::<serde_json::Value>(notes).ok(),
        None => parse_decorated_json(text).and_then(|mut output| {
            output
                .get_mut("hookAnnotations")
                .map(serde_json::Value::take)
        }),
    };
    notes
        .as_ref()
        .and_then(serde_json::Value::as_array)
        .is_some_and(|items| items.iter().any(|note| note == super::REWRITTEN_READ_NOTE))
}

fn strip_trailing_hook_annotations(text: &str) -> &str {
    match text.rsplit_once(HOOK_ANNOTATION_SEPARATOR) {
        Some((before, _)) => before,
        None => text,
    }
}

fn parse_decorated_json(text: &str) -> Option<serde_json::Value> {
    let body = strip_trailing_hook_annotations(strip_leading_stale_note(text));
    serde_json::from_str(body).ok()
}

pub(super) fn is_truncated_read_output(text: &str) -> bool {
    text.contains("[Output truncated. Continue reading with offset:")
        || text.contains(". Output truncated.")
}

pub(super) fn extract_read_sha256(text: &str) -> Option<String> {
    for line in text.lines() {
        if let Some(hash) = line
            .strip_prefix("[sha256 for patch: ")
            .and_then(|rest| rest.strip_suffix(']'))
        {
            if is_hex_sha256(hash) {
                return Some(hash.to_ascii_lowercase());
            }
        }
    }
    None
}

pub(super) fn extract_read_lines_sha256(text: &str) -> Option<String> {
    let body = strip_trailing_hook_annotations(strip_leading_stale_note(text));
    if let Some(first_line) = body.lines().next() {
        if let Some(rest) = first_line.split(" | sha256: ").nth(1) {
            let hash = rest.split(" | ").next().unwrap_or(rest).trim();
            if is_hex_sha256(hash) {
                return Some(hash.to_ascii_lowercase());
            }
        }
    }
    extract_json_sha256(body)
}

pub(super) fn extract_json_path(text: &str, workspace_root: &Path) -> Option<String> {
    let value = parse_decorated_json(text)?;
    let raw = value.get("path").and_then(serde_json::Value::as_str)?;
    canonicalize_workspace_path(workspace_root, raw)
}

pub(super) fn extract_json_sha256(text: &str) -> Option<String> {
    let value = parse_decorated_json(text)?;
    let hash = value.get("sha256").and_then(serde_json::Value::as_str)?;
    is_hex_sha256(hash).then(|| hash.to_ascii_lowercase())
}

/// Extract a matching file entry's post-edit `sha256` from `files[*]` (e.g.,
/// updated by a formatter on `write`/`edit`/`edit_notebook`).
pub(super) fn extract_matching_file_sha256(
    text: &str,
    canonical_path: &str,
    workspace_root: &Path,
) -> Option<String> {
    let value = parse_decorated_json(text)?;
    let files = value.get("files")?.as_array()?;
    for entry in files {
        let Some(raw_path) = entry
            .get("relativePath")
            .or_else(|| entry.get("filePath"))
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        let Some(canon) = canonicalize_workspace_path(workspace_root, raw_path) else {
            continue;
        };
        if canon != canonical_path {
            continue;
        }
        if let Some(hash) = entry.get("sha256").and_then(serde_json::Value::as_str) {
            if is_hex_sha256(hash) {
                return Some(hash.to_ascii_lowercase());
            }
        }
    }
    None
}

pub(super) fn extract_patch_edits(text: &str, workspace_root: &Path) -> Vec<(String, String)> {
    let Some(value) = parse_decorated_json(text) else {
        return Vec::new();
    };
    let Some(files) = value.get("files").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut edits = Vec::new();
    for entry in files {
        let Some(raw_path) = entry
            .get("relativePath")
            .or_else(|| entry.get("filePath"))
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        let Some(hash) = entry.get("sha256").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if is_hex_sha256(hash) {
            if let Some(canon) = canonicalize_workspace_path(workspace_root, raw_path) {
                edits.push((canon, hash.to_ascii_lowercase()));
            }
        }
    }
    edits
}
