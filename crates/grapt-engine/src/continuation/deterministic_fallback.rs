//! Deterministic in-turn compaction checkpoint built solely from durable
//! session history when model-written summarization fails.
//!
//! Produces a strictly bounded, restart-reproducible checkpoint listing:
//! - Governing objective status
//! - Active files and edits
//! - Decayed tool-call receipts carrying `call_id` + `artifact_id`
//! - Unresolved tool failures

use std::collections::BTreeSet;
use std::fmt::Write as _;

use grapt_session::inbox::{ExposedStore, Inbox, InboxError, PromotedInputKind};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{EventSeq, MessageId, SessionId};

use crate::continuation::retained_facts::{
    collect_tool_receipts, RetainedFactsError, SettledToolReceipt,
};
use crate::continuation::rows::MAX_CONTINUATION_ROWS;
use crate::continuation::tool_outputs::ToolOutputFormatHost;
use crate::continuation::user_input;

/// Heading marking a deterministic compaction checkpoint.
pub const FALLBACK_HEADING: &str = "## Deterministic Compaction Checkpoint";
/// Default byte bound for a full deterministic compaction checkpoint.
pub const MAX_CHECKPOINT_BYTES: usize = 4 * 1024;
/// Tight fallback bound used when a full checkpoint exceeds the window ceiling
/// while the protected minimum still fits.
pub const MAX_MINIMAL_CHECKPOINT_BYTES: usize = 512;

const MAX_OBJECTIVE_PREVIEW: usize = 320;
const MAX_ACTIVE_FILES: usize = 16;
const MAX_FAILURE_LINES: usize = 8;

#[derive(Debug, thiserror::Error)]
pub enum DeterministicFallbackError {
    #[error("{0}")]
    Facts(#[from] RetainedFactsError),
    #[error("{0}")]
    UserInput(#[from] user_input::UserInputError),
    #[error("earlier user inputs are unreadable: {0}")]
    EarlierInputs(#[source] InboxError),
}

/// Build a bounded deterministic compaction checkpoint from durable history
/// before `until`, guaranteed `<= max_bytes` on a UTF-8 character boundary.
pub fn build_checkpoint<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    session: &SessionId,
    current: &MessageId,
    until: EventSeq,
    max_bytes: usize,
) -> Result<String, DeterministicFallbackError> {
    let (objective, latest_earlier) =
        objective_previews(inbox, artifacts, session, current, until)?;
    let (receipts, omitted_calls) =
        collect_tool_receipts(inbox.store(), artifacts, host, session, until)?;
    let active_files = extract_active_files(&receipts);
    let failures: Vec<&SettledToolReceipt> = receipts.iter().filter(|r| r.is_failure).collect();

    if max_bytes <= MAX_MINIMAL_CHECKPOINT_BYTES {
        let artifact_count = receipts.iter().filter(|r| r.artifact_id.is_some()).count();
        return Ok(build_minimal_checkpoint(
            until,
            objective.as_deref(),
            receipts.len(),
            artifact_count,
            failures.len(),
            max_bytes,
        ));
    }

    let mut out = String::new();
    let _ = writeln!(out, "{FALLBACK_HEADING}");
    let _ = writeln!(
        out,
        "Model summarization failed; compacted deterministically from durable history before seq {}.",
        until.value()
    );
    out.push_str("\n### Governing Objective Status\n");
    match &objective {
        Some(first) => {
            let _ = writeln!(out, "- Original objective: {first}");
        }
        None => {
            out.push_str("- Current user input is the active objective.\n");
        }
    }
    if let Some(latest) = &latest_earlier {
        let _ = writeln!(out, "- Latest earlier instruction: {latest}");
    }

    if !active_files.is_empty() {
        out.push_str("\n### Active Files & Edits\n");
        for (path, edited) in active_files.iter().take(MAX_ACTIVE_FILES) {
            let role = if *edited { "edited" } else { "inspected" };
            let _ = writeln!(out, "- {path} ({role})");
        }
        if active_files.len() > MAX_ACTIVE_FILES {
            let _ = writeln!(
                out,
                "- ({} additional files omitted)",
                active_files.len() - MAX_ACTIVE_FILES
            );
        }
    }

    if !failures.is_empty() {
        let mut section = String::from("\n### Unresolved Failures\n");
        for failure in failures.iter().rev().take(MAX_FAILURE_LINES).rev() {
            let _ = writeln!(section, "{}", failure.format_line());
        }
        append_bounded(&mut out, &section, max_bytes);
    }

    if !receipts.is_empty() {
        let header = if omitted_calls {
            format!(
                "\n### Decayed Tool-Call Receipts (earlier calls omitted; newest {})\n",
                receipts.len()
            )
        } else {
            format!("\n### Decayed Tool-Call Receipts ({})\n", receipts.len())
        };
        if out.len() + header.len() <= max_bytes {
            out.push_str(&header);
            // Keep newest receipts first when space is tight, printed oldest first.
            let mut kept_lines = Vec::new();
            let mut used = out.len();
            let reserve = 64usize;
            for receipt in receipts.iter().rev() {
                let line = format!("{}\n", receipt.format_line());
                if used + line.len() + reserve > max_bytes {
                    break;
                }
                used += line.len();
                kept_lines.push(line);
            }
            let omitted = receipts.len().saturating_sub(kept_lines.len());
            if omitted > 0 {
                let note = format!(
                    "- ({omitted} earlier receipts omitted; use history({{}}) to list all calls)\n"
                );
                if out.len() + note.len() <= max_bytes {
                    out.push_str(&note);
                }
            }
            for line in kept_lines.iter().rev() {
                if out.len() + line.len() <= max_bytes {
                    out.push_str(line);
                }
            }
        }
    }

    Ok(truncate_utf8(&out, max_bytes))
}

/// Compact minimal checkpoint guaranteed to stay within `max_bytes`.
pub fn build_minimal_checkpoint(
    until: EventSeq,
    objective: Option<&str>,
    settled_calls: usize,
    artifacts: usize,
    failures: usize,
    max_bytes: usize,
) -> String {
    let mut out = format!(
        "{FALLBACK_HEADING}\nCompacted deterministically before seq {}. Settled calls: {settled_calls} (artifacts: {artifacts}, failures: {failures}); recover exact outputs with history({{}}).\n",
        until.value()
    );
    if let Some(obj) = objective {
        let remaining = max_bytes.saturating_sub(out.len() + 16);
        if remaining >= 24 {
            let clipped = single_line_preview(obj, remaining);
            let _ = writeln!(out, "Objective: {clipped}");
        }
    }
    truncate_utf8(&out, max_bytes)
}

fn objective_previews<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    current: &MessageId,
    until: EventSeq,
) -> Result<(Option<String>, Option<String>), DeterministicFallbackError> {
    let users = match inbox.promoted_messages_window(session, until, MAX_CONTINUATION_ROWS) {
        Ok(users) => users,
        Err(InboxError::PromotedPageTooLong { .. }) => {
            return Ok((
                Some(
                    "Earlier user inputs exceed retained bound; recover with read_history({})."
                        .to_owned(),
                ),
                None,
            ));
        }
        Err(error) => return Err(DeterministicFallbackError::EarlierInputs(error)),
    };
    let mut users: Vec<_> = users
        .into_iter()
        .filter(|user| user.kind == PromotedInputKind::User && &user.input != current)
        .collect();
    for user in &mut users {
        user_input::omit_failed_input(inbox, artifacts, session, current, user)?;
    }
    let first = users
        .first()
        .map(|user| single_line_preview(&user.text, MAX_OBJECTIVE_PREVIEW));
    let latest = (users.len() > 1)
        .then(|| users.last())
        .flatten()
        .map(|user| single_line_preview(&user.text, MAX_OBJECTIVE_PREVIEW));
    Ok((first, latest))
}

fn extract_active_files(receipts: &[SettledToolReceipt]) -> Vec<(String, bool)> {
    let mut edited = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut ordered = Vec::new();
    for receipt in receipts {
        let is_mutation = matches!(
            receipt.tool.to_ascii_lowercase().as_str(),
            "edit"
                | "write"
                | "write_file"
                | "str_replace"
                | "multiedit"
                | "patch"
                | "apply_patch"
                | "edit_notebook"
        );
        for path in paths_from_arguments(&receipt.arguments) {
            if is_mutation {
                edited.insert(path.clone());
            }
            if seen.insert(path.clone()) {
                ordered.push(path);
            }
        }
    }
    ordered
        .into_iter()
        .map(|path| {
            let was_edited = edited.contains(&path);
            (path, was_edited)
        })
        .collect()
}

fn paths_from_arguments(arguments: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return paths;
    };
    let Some(object) = value.as_object() else {
        return paths;
    };
    for key in ["path", "file_path", "filePath", "target", "file"] {
        if let Some(raw) = object.get(key).and_then(serde_json::Value::as_str) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && trimmed.len() <= 256 && !trimmed.chars().any(char::is_control)
            {
                paths.push(trimmed.to_owned());
            }
        }
    }
    if let Some(patch) = object
        .get("patch")
        .or_else(|| object.get("input"))
        .and_then(serde_json::Value::as_str)
    {
        for line in patch.lines() {
            for prefix in ["*** Update File: ", "*** Add File: ", "*** Delete File: "] {
                if let Some(rest) = line.strip_prefix(prefix) {
                    let trimmed = rest.trim();
                    if !trimmed.is_empty() && trimmed.len() <= 256 {
                        paths.push(trimmed.to_owned());
                    }
                }
            }
        }
    }
    paths
}

fn single_line_preview(text: &str, limit: usize) -> String {
    let mut clean = String::with_capacity(text.len().min(limit));
    let mut prev_ws = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !clean.is_empty() {
                clean.push(' ');
            }
            prev_ws = true;
        } else {
            clean.push(ch);
            prev_ws = false;
        }
        if clean.len() >= limit {
            break;
        }
    }
    let trimmed = clean.trim_end();
    if text.len() > limit {
        let cut = truncate_utf8(trimmed, limit.saturating_sub(3));
        format!("{cut}...")
    } else {
        trimmed.to_owned()
    }
}

fn append_bounded(target: &mut String, section: &str, max_bytes: usize) {
    if target.len() + section.len() <= max_bytes {
        target.push_str(section);
        return;
    }
    let remaining = max_bytes.saturating_sub(target.len());
    if remaining >= 48 {
        target.push_str(&truncate_utf8(section, remaining));
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_types::{ArtifactId, ToolCallId};

    #[test]
    fn extracts_active_files_and_edit_status_from_receipts() -> Result<(), String> {
        let receipts = vec![
            SettledToolReceipt {
                call_id: ToolCallId::new("c1").ok_or("c1")?,
                artifact_id: Some(ArtifactId::new("art_1").ok_or("art_1")?),
                tool: "read".to_owned(),
                arguments: r#"{"path":"src/main.rs"}"#.to_owned(),
                arguments_preview: r#"{"path":"src/main.rs"}"#.to_owned(),
                outcome_text: "completed, 120 output bytes".to_owned(),
                is_failure: false,
            },
            SettledToolReceipt {
                call_id: ToolCallId::new("c2").ok_or("c2")?,
                artifact_id: None,
                tool: "edit".to_owned(),
                arguments: r#"{"file_path":"src/main.rs"}"#.to_owned(),
                arguments_preview: r#"{"file_path":"src/main.rs"}"#.to_owned(),
                outcome_text: "completed, no output".to_owned(),
                is_failure: false,
            },
            SettledToolReceipt {
                call_id: ToolCallId::new("c3").ok_or("c3")?,
                artifact_id: Some(ArtifactId::new("art_3").ok_or("art_3")?),
                tool: "apply_patch".to_owned(),
                arguments: r#"{"patch":"*** Begin Patch\n*** Update File: src/lib.rs\n@@\n"}"#
                    .to_owned(),
                arguments_preview: "...".to_owned(),
                outcome_text: "completed, 40 output bytes".to_owned(),
                is_failure: false,
            },
        ];
        assert_eq!(
            extract_active_files(&receipts),
            vec![
                ("src/main.rs".to_owned(), true),
                ("src/lib.rs".to_owned(), true)
            ]
        );
        Ok(())
    }

    #[test]
    fn minimal_checkpoint_respects_utf8_and_byte_bound() {
        let objective = "é".repeat(400);
        let text = build_minimal_checkpoint(
            EventSeq::new(42),
            Some(&objective),
            10,
            6,
            2,
            MAX_MINIMAL_CHECKPOINT_BYTES,
        );
        assert!(text.starts_with(FALLBACK_HEADING));
        assert!(text.contains("seq 42"));
        assert!(text.contains("Settled calls: 10 (artifacts: 6, failures: 2)"));
        assert!(text.contains("history({})"));
        assert!(text.len() <= MAX_MINIMAL_CHECKPOINT_BYTES);
    }
}
