//! Pure path normalization, artifact text reading, and SHA-256 / exit-code
//! extraction helpers for [`super::WorkingState`].

use std::path::{Component, Path, PathBuf};

use grapt_store::artifact::{ArtifactStore, FilesystemArtifactStore, ReadBudget};
use grapt_types::{ArtifactId, ArtifactRef, CaptureDisposition, ToolTerminalOutcome};
use ring::digest::{digest, SHA256};

const MAX_WORKING_STATE_ARTIFACT_BYTES: usize = 256 * 1024;
const SHELL_TAIL_PROBE_BYTES: u64 = 4_096;
const MAX_FAILURE_TARGET_CHARS: usize = 128;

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

pub(super) fn canonicalize_workspace_path(workspace_root: &Path, raw: &str) -> String {
    let path = Path::new(raw);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    };
    canonical_path_key(&joined)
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

pub(super) fn terminal_artifact_id(outcome: &ToolTerminalOutcome) -> Option<&ArtifactId> {
    match outcome {
        ToolTerminalOutcome::Completed { output } => output.as_ref().map(|a| a.reference().id()),
        ToolTerminalOutcome::Failed { detail, .. } => detail.as_ref().map(|a| a.reference().id()),
        ToolTerminalOutcome::Cancelled { .. } | ToolTerminalOutcome::ResultMissing => None,
    }
}

pub(super) fn read_args_json(
    artifacts: &FilesystemArtifactStore,
    payload: Option<&(ArtifactRef, CaptureDisposition)>,
) -> Option<serde_json::Value> {
    let (reference, disposition) = payload?;
    let text = read_bounded_text(artifacts, reference, *disposition)?;
    serde_json::from_str(&text).ok()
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

pub(super) fn probe_shell_nonzero_exit(
    artifacts: &FilesystemArtifactStore,
    reference: &ArtifactRef,
    disposition: CaptureDisposition,
) -> Option<bool> {
    if !disposition.is_complete() {
        return None;
    }
    let len = reference.length();
    let offset = len.saturating_sub(SHELL_TAIL_PROBE_BYTES);
    let budget = ReadBudget::new(SHELL_TAIL_PROBE_BYTES.max(64 * 1024))?;
    let page = artifacts.fetch(reference, offset, budget).ok()?;
    let tail = String::from_utf8_lossy(page.bytes());
    let trimmed = tail.trim_end_matches(['\n', '\r', ' ']);
    if let Some(last) = trimmed.lines().next_back() {
        let last = last.trim();
        if let Some(code) = last
            .strip_prefix("Command exited with code ")
            .and_then(|rest| rest.strip_suffix('.'))
            .and_then(|num| num.parse::<i64>().ok())
        {
            return Some(code != 0);
        }
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(code) = value.get("exit_code").and_then(serde_json::Value::as_i64) {
            return Some(code != 0);
        }
    }
    None
}

pub(super) fn is_path_tool(tool: &str) -> bool {
    matches!(
        tool,
        "read" | "read_lines" | "edit" | "write" | "grep" | "glob" | "list"
    )
}

pub(super) fn extract_target(
    tool: &str,
    args: Option<&serde_json::Value>,
    workspace_root: &Path,
) -> Option<String> {
    let args = args?;
    if is_path_tool(tool) {
        return extract_canonical_path(args, workspace_root);
    }
    if matches!(tool, "shell" | "exec_command") {
        let cmd = args
            .get("command")
            .or_else(|| args.get("cmd"))
            .and_then(serde_json::Value::as_str)?;
        return Some(cmd.chars().take(MAX_FAILURE_TARGET_CHARS).collect());
    }
    None
}

pub(super) fn extract_canonical_path(
    args: &serde_json::Value,
    workspace_root: &Path,
) -> Option<String> {
    let raw = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .and_then(serde_json::Value::as_str)?;
    if raw.is_empty() {
        return None;
    }
    Some(canonicalize_workspace_path(workspace_root, raw))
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
    let body = strip_leading_stale_note(text);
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

pub(super) fn extract_json_sha256(text: &str) -> Option<String> {
    let body = strip_leading_stale_note(text);
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let hash = value.get("sha256").and_then(serde_json::Value::as_str)?;
    is_hex_sha256(hash).then(|| hash.to_ascii_lowercase())
}

pub(super) fn extract_patch_edits(text: &str, workspace_root: &Path) -> Vec<(String, String)> {
    let body = strip_leading_stale_note(text);
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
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
            edits.push((
                canonicalize_workspace_path(workspace_root, raw_path),
                hash.to_ascii_lowercase(),
            ));
        }
    }
    edits
}
