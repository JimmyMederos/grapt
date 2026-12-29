//! Deterministic in-turn compaction checkpoint built solely from durable
//! session history when model-written summarization fails.
//!
//! Produces a strictly bounded, restart-reproducible checkpoint listing:
//! - Governing objective status
//! - Prior committed summary (carried forward across chained fallbacks)
//! - Active files and verified edit status
//! - Failed tool calls (including nonzero shell exits and unknown effects)
//! - Decayed tool-call receipts carrying `call_id` + `artifact_id`

use std::collections::BTreeMap;
use std::fmt::Write as _;

use grapt_session::inbox::{ExposedStore, Inbox, InboxError, PromotedInputKind};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{EventSeq, MessageId, SessionId};

use crate::continuation::retained::{RetainedContext, RetainedError, RetainedSummary};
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
const MAX_PRIOR_SUMMARY_BYTES: usize = 1024;
const MAX_ACTIVE_FILES_BYTES: usize = 768;
const MAX_FAILURES_BYTES: usize = 896;

#[derive(Debug, thiserror::Error)]
pub enum DeterministicFallbackError {
    #[error("{0}")]
    Facts(#[from] RetainedFactsError),
    #[error("{0}")]
    UserInput(#[from] user_input::UserInputError),
    #[error("cannot replace unreadable retained context: {0}")]
    PriorSummary(#[from] RetainedError),
    #[error("earlier user inputs are unreadable: {0}")]
    EarlierInputs(#[source] InboxError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileRole {
    Inspected,
    Edited,
    EditAttemptFailed,
    EditEffectUnknown,
}

impl FileRole {
    fn label(self) -> &'static str {
        match self {
            Self::Inspected => "inspected",
            Self::Edited => "edited",
            Self::EditAttemptFailed => "edit failed",
            Self::EditEffectUnknown => "effect unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PriorSummary {
    Text(String),
    ProviderOpaque,
}

#[derive(Debug, Clone, Copy)]
struct MinimalCounts {
    settled: usize,
    artifacts: usize,
    failures: usize,
    omitted_calls: bool,
}

/// Generated section delimiters inside a deterministic fallback checkpoint.
/// Used to bound `### Prior Summary` unwrapping so model-written H3 subheadings
/// (such as `### State` or `### Open items`) inside the prior summary survive
/// chained fallbacks intact.
const GENERATED_SECTION_DELIMITERS: [&str; 3] = [
    "\n### Active Files & Edits\n",
    "\n### Failed Calls\n",
    "\n### Decayed Tool-Call Receipts (",
];

/// Recovery capabilities of the final coding request, after tool filtering.
#[derive(Debug, Default, Clone, Copy)]
pub struct HistoryTools {
    pub history: bool,
    pub read_history: bool,
}

impl HistoryTools {
    fn output_hint(self) -> &'static str {
        if self.history {
            "; recover exact outputs with history({})"
        } else {
            ""
        }
    }

    fn input_hint(self) -> &'static str {
        if self.read_history {
            "; recover earlier messages with read_history({})"
        } else {
            ""
        }
    }
}

/// Output limits and recovery guidance for one checkpoint.
#[derive(Debug, Clone, Copy)]
pub struct CheckpointOptions {
    pub max_bytes: usize,
    pub tools: HistoryTools,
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
    options: CheckpointOptions,
) -> Result<String, DeterministicFallbackError> {
    let CheckpointOptions { max_bytes, tools } = options;
    let (objective, latest_earlier) =
        objective_previews(inbox, artifacts, session, current, until, tools)?;
    let prior_summary = load_prior_summary(inbox, artifacts, session, current)?;
    let (receipts, omitted_calls) =
        collect_tool_receipts(inbox.store(), artifacts, host, session, until)?;
    let active_files = extract_active_files(&receipts);
    let failures: Vec<&SettledToolReceipt> = receipts.iter().filter(|r| r.is_failure).collect();

    if max_bytes <= MAX_MINIMAL_CHECKPOINT_BYTES {
        let artifact_count = receipts.iter().filter(|r| r.artifact_id.is_some()).count();
        return Ok(build_minimal_checkpoint(
            until,
            objective.as_deref(),
            MinimalCounts {
                settled: receipts.len(),
                artifacts: artifact_count,
                failures: failures.len(),
                omitted_calls,
            },
            prior_summary.as_ref(),
            options,
        ));
    }

    let mut out = String::new();
    write_header_and_objective(
        &mut out,
        until,
        objective.as_deref(),
        latest_earlier.as_deref(),
    );
    match prior_summary.as_ref() {
        Some(PriorSummary::Text(prior)) => {
            let prior_budget = MAX_PRIOR_SUMMARY_BYTES.min(max_bytes / 4);
            append_prior_summary(&mut out, prior, prior_budget, max_bytes);
        }
        Some(PriorSummary::ProviderOpaque) => {
            let prior_budget = MAX_PRIOR_SUMMARY_BYTES.min(max_bytes / 4);
            append_prior_summary(
                &mut out,
                "Prior provider-managed summary omitted (opaque).",
                prior_budget,
                max_bytes,
            );
        }
        None => {}
    }
    if !active_files.is_empty() {
        let files_budget = MAX_ACTIVE_FILES_BYTES.min(max_bytes / 5);
        append_active_files(&mut out, &active_files, files_budget, max_bytes);
    }
    if !failures.is_empty() {
        let failures_budget = MAX_FAILURES_BYTES.min(max_bytes / 4);
        append_failed_calls(&mut out, &failures, failures_budget, options);
    }
    if !receipts.is_empty() {
        append_receipts(&mut out, &receipts, omitted_calls, options);
    }
    Ok(truncate_utf8(&out, max_bytes))
}

fn write_header_and_objective(
    out: &mut String,
    until: EventSeq,
    objective: Option<&str>,
    latest_earlier: Option<&str>,
) {
    let _ = writeln!(out, "{FALLBACK_HEADING}");
    let _ = writeln!(
        out,
        "Model summarization failed; compacted deterministically from durable history before seq {}.",
        until.value()
    );
    out.push_str("\n### Governing Objective Status\n");
    match objective {
        Some(first) => {
            let _ = writeln!(out, "- Original objective: {first}");
        }
        None => {
            out.push_str("- Current user input is the active objective.\n");
        }
    }
    if let Some(latest) = latest_earlier {
        let _ = writeln!(out, "- Latest earlier instruction: {latest}");
    }
}

fn append_prior_summary(out: &mut String, prior: &str, section_budget: usize, max_bytes: usize) {
    let trimmed = prior.trim();
    if trimmed.is_empty() {
        return;
    }
    let header = "\n### Prior Summary\n";
    let cap = section_budget.min(max_bytes.saturating_sub(out.len()));
    if cap <= header.len() + 32 {
        return;
    }
    let body_cap = cap - header.len() - 1;
    out.push_str(header);
    if trimmed.len() <= body_cap {
        out.push_str(trimmed);
        out.push('\n');
        return;
    }
    let reserve_note = format!(
        "\n[prior summary truncated: first {0} of {0} bytes]\n",
        trimmed.len()
    );
    let kept_cap = body_cap.saturating_sub(reserve_note.len());
    let kept = truncate_utf8(trimmed, kept_cap);
    out.push_str(&kept);
    let _ = writeln!(
        out,
        "\n[prior summary truncated: first {} of {} bytes]",
        kept.len(),
        trimmed.len()
    );
}

fn append_active_files(
    out: &mut String,
    active_files: &[(String, FileRole)],
    section_budget: usize,
    max_bytes: usize,
) {
    let header = "\n### Active Files & Edits\n";
    let cap = section_budget.min(max_bytes.saturating_sub(out.len()));
    if cap <= header.len() + 48 {
        return;
    }
    let start_len = out.len();
    let limit = start_len + cap;
    let omission_reserve = 48usize;
    out.push_str(header);
    let mut kept = 0usize;
    for (path, role) in active_files.iter().take(MAX_ACTIVE_FILES) {
        let line = format!("- {path} ({})\n", role.label());
        if out.len() + line.len() + omission_reserve > limit {
            break;
        }
        out.push_str(&line);
        kept += 1;
    }
    let omitted = active_files.len().saturating_sub(kept);
    if omitted > 0 {
        let note = format!("- ({omitted} additional files omitted)\n");
        if out.len() + note.len() <= limit {
            out.push_str(&note);
        }
    }
}

fn append_failed_calls(
    out: &mut String,
    failures: &[&SettledToolReceipt],
    section_budget: usize,
    options: CheckpointOptions,
) {
    let CheckpointOptions { max_bytes, tools } = options;
    let header = "\n### Failed Calls\n";
    let cap = section_budget.min(max_bytes.saturating_sub(out.len()));
    if cap <= header.len() + 64 {
        return;
    }
    let limit = out.len() + cap;
    let omission_reserve = 72usize;
    out.push_str(header);
    let mut kept_lines = Vec::new();
    let mut used = out.len();
    for failure in failures.iter().rev().take(MAX_FAILURE_LINES) {
        let line = format!("{}\n", failure.format_line(tools.history));
        if used + line.len() + omission_reserve > limit {
            break;
        }
        used += line.len();
        kept_lines.push(line);
    }
    let omitted = failures.len().saturating_sub(kept_lines.len());
    if omitted > 0 {
        let note = format!(
            "- ({omitted} earlier failed calls omitted{})\n",
            tools.output_hint()
        );
        if out.len() + note.len() <= limit {
            out.push_str(&note);
        }
    }
    for line in kept_lines.iter().rev() {
        if out.len() + line.len() <= limit {
            out.push_str(line);
        }
    }
}

fn append_receipts(
    out: &mut String,
    receipts: &[SettledToolReceipt],
    omitted_calls: bool,
    options: CheckpointOptions,
) {
    let CheckpointOptions { max_bytes, tools } = options;
    let header = if omitted_calls {
        format!(
            "\n### Decayed Tool-Call Receipts (earlier calls omitted; newest {})\n",
            receipts.len()
        )
    } else {
        format!("\n### Decayed Tool-Call Receipts ({})\n", receipts.len())
    };
    if out.len() + header.len() > max_bytes {
        return;
    }
    out.push_str(&header);
    // Keep newest receipts first when space is tight, printed oldest first.
    let mut kept_lines = Vec::new();
    let mut used = out.len();
    let reserve = 76usize;
    for receipt in receipts.iter().rev() {
        let line = format!("{}\n", receipt.format_line(tools.history));
        if used + line.len() + reserve > max_bytes {
            break;
        }
        used += line.len();
        kept_lines.push(line);
    }
    let omitted = receipts.len().saturating_sub(kept_lines.len());
    if omitted > 0 {
        let note = format!(
            "- ({omitted} earlier receipts omitted{})\n",
            tools.output_hint()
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

/// Compact minimal checkpoint guaranteed to stay within `max_bytes`.
fn build_minimal_checkpoint(
    until: EventSeq,
    objective: Option<&str>,
    counts: MinimalCounts,
    prior: Option<&PriorSummary>,
    options: CheckpointOptions,
) -> String {
    let CheckpointOptions { max_bytes, tools } = options;
    let mut out = if counts.omitted_calls {
        format!(
            "{FALLBACK_HEADING}\nCompacted deterministically before seq {}. Newest {} settled calls (earlier omitted; artifacts: {}, failures: {}){}.\n",
            until.value(),
            counts.settled,
            counts.artifacts,
            counts.failures,
            tools.output_hint(),
        )
    } else {
        format!(
            "{FALLBACK_HEADING}\nCompacted deterministically before seq {}. Settled calls: {} (artifacts: {}, failures: {}){}.\n",
            until.value(),
            counts.settled,
            counts.artifacts,
            counts.failures,
            tools.output_hint(),
        )
    };
    let note = match prior {
        Some(PriorSummary::Text(_)) => Some("Prior summary omitted (minimal budget).\n"),
        Some(PriorSummary::ProviderOpaque) => {
            Some("Prior provider-managed summary omitted (opaque).\n")
        }
        None => None,
    };
    if let Some(note) = note {
        if out.len() + note.len() <= max_bytes {
            out.push_str(note);
        }
    }
    if let Some(obj) = objective {
        let remaining = max_bytes.saturating_sub(out.len() + 16);
        if remaining >= 24 {
            let clipped = single_line_preview(obj, remaining);
            let _ = writeln!(out, "Objective: {clipped}");
        }
    }
    truncate_utf8(&out, max_bytes)
}

fn load_prior_summary<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    current: &MessageId,
) -> Result<Option<PriorSummary>, RetainedError> {
    let Some(retained) = RetainedContext::load_for_checkpoint(inbox, artifacts, session, current)?
    else {
        return Ok(None);
    };
    Ok(match retained.summary {
        RetainedSummary::Text(text) => {
            unwrap_prior_summary(&text, retained.omit_tool_ledger).map(PriorSummary::Text)
        }
        RetainedSummary::Provider(_) => Some(PriorSummary::ProviderOpaque),
    })
}

/// Unwrap nested `### Prior Summary` when the prior summary has durable
/// deterministic-fallback provenance (`is_fallback`) and starts with
/// `FALLBACK_HEADING`, stopping only at generated checkpoint section headings so
/// model-written `###` subheadings survive chained fallbacks intact.
fn unwrap_prior_summary(text: &str, is_fallback: bool) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !is_fallback || !trimmed.starts_with(FALLBACK_HEADING) {
        return Some(trimmed.to_owned());
    }
    let marker = "\n### Prior Summary\n";
    let start = trimmed.find(marker)? + marker.len();
    let rest = &trimmed[start..];
    let end = GENERATED_SECTION_DELIMITERS
        .iter()
        .filter_map(|delimiter| rest.find(delimiter))
        .min()
        .unwrap_or(rest.len());
    let body = rest[..end].trim();
    (!body.is_empty()).then(|| body.to_owned())
}

fn objective_previews<S: ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    current: &MessageId,
    until: EventSeq,
    tools: HistoryTools,
) -> Result<(Option<String>, Option<String>), DeterministicFallbackError> {
    let users = match inbox.promoted_messages_window(session, until, MAX_CONTINUATION_ROWS) {
        Ok(users) => users,
        Err(InboxError::PromotedPageTooLong { .. }) => {
            return Ok((
                Some(format!(
                    "Earlier user inputs exceed retained bound{}.",
                    tools.input_hint()
                )),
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
        if matches!(
            user_input::omit_failed_input(inbox, artifacts, session, current, user)?,
            user_input::FailedInputDisposition::Omitted
        ) && !tools.read_history
        {
            if let Some(notice) = user_input::withdraw_omission(&user.text) {
                user.text = notice;
            }
        }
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

fn is_multi_op_patch(tool: &str, arguments: &str) -> bool {
    let lower = tool.to_ascii_lowercase();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    match lower.as_str() {
        "patch" => object
            .get("operations")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|ops| ops.len() > 1),
        "apply_patch" => object
            .get("patch")
            .or_else(|| object.get("input"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|patch| {
                patch
                    .lines()
                    .filter(|line| {
                        line.starts_with("*** Update File: ")
                            || line.starts_with("*** Add File: ")
                            || line.starts_with("*** Delete File: ")
                            || line.starts_with("*** Move to: ")
                    })
                    .count()
                    > 1
            }),
        "multiedit" => true,
        _ => false,
    }
}

fn extract_active_files(receipts: &[SettledToolReceipt]) -> Vec<(String, FileRole)> {
    let mut roles: BTreeMap<String, FileRole> = BTreeMap::new();
    let mut ordered = Vec::new();
    for receipt in receipts {
        let tool = grapt_types::tool_lens::arguments::recorded_tool(&receipt.tool);
        let is_mutation = matches!(
            tool.to_ascii_lowercase().as_str(),
            "edit"
                | "write"
                | "str_replace"
                | "multiedit"
                | "patch"
                | "apply_patch"
                | "edit_notebook"
        );
        let multi_op_failed =
            receipt.is_failure && is_multi_op_patch(&receipt.tool, &receipt.arguments);
        for path in paths_from_arguments(tool, &receipt.arguments) {
            let current = roles.get(&path).copied();
            let Some(next) = (if is_mutation {
                if receipt.effect_unknown || multi_op_failed {
                    Some(FileRole::EditEffectUnknown)
                } else if !receipt.is_failure {
                    Some(FileRole::Edited)
                } else {
                    Some(match current {
                        Some(FileRole::Edited) => FileRole::Edited,
                        Some(FileRole::EditEffectUnknown) => FileRole::EditEffectUnknown,
                        Some(FileRole::Inspected | FileRole::EditAttemptFailed) | None => {
                            FileRole::EditAttemptFailed
                        }
                    })
                }
            } else if receipt.is_failure {
                current
            } else {
                Some(current.unwrap_or(FileRole::Inspected))
            }) else {
                continue;
            };
            if !roles.contains_key(&path) {
                ordered.push(path.clone());
            }
            roles.insert(path, next);
        }
    }
    ordered
        .into_iter()
        .filter_map(|path| roles.get(&path).copied().map(|role| (path, role)))
        .collect()
}

fn push_valid_path(paths: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && trimmed.len() <= 256 && !trimmed.chars().any(char::is_control) {
        paths.push(trimmed.to_owned());
    }
}

fn paths_from_arguments(tool: &str, arguments: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let Some(object) = crate::call_repair::recorded_arguments(None, tool, arguments) else {
        return paths;
    };
    for key in ["path", "file_path", "filePath", "target", "file"] {
        if key == "target" && matches!(tool, "edit" | "send_message") {
            continue;
        }
        if let Some(raw) = object.get(key).and_then(serde_json::Value::as_str) {
            push_valid_path(&mut paths, raw);
        }
    }
    if let Some(operations) = object
        .get("operations")
        .and_then(serde_json::Value::as_array)
    {
        for op in operations {
            if let Some(op_obj) = op.as_object() {
                for key in ["path", "from", "to"] {
                    if let Some(raw) = op_obj.get(key).and_then(serde_json::Value::as_str) {
                        push_valid_path(&mut paths, raw);
                    }
                }
            }
        }
    }
    if let Some(patch) = object
        .get("patch")
        .or_else(|| object.get("input"))
        .and_then(serde_json::Value::as_str)
    {
        for line in patch.lines() {
            for prefix in [
                "*** Update File: ",
                "*** Add File: ",
                "*** Delete File: ",
                "*** Move to: ",
            ] {
                if let Some(rest) = line.strip_prefix(prefix) {
                    push_valid_path(&mut paths, rest);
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
        } else if !ch.is_control() {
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
    use crate::continuation::retained_facts::tests::StubHost;
    use crate::test_clock::FixedClock;
    use grapt_types::{ArtifactId, ToolCallId};

    #[test]
    fn repaired_read_keeps_its_path_in_fallback() {
        assert_eq!(
            paths_from_arguments(
                "read",
                r#"{"Path":"big.rs","StartLine":500.0,"EndLine":559.0,}"#
            ),
            ["big.rs"]
        );
    }

    #[test]
    fn extracts_honest_file_roles_and_rejects_control_chars_in_patch_paths() -> Result<(), String> {
        let mk = |id, tool: &str, args: &str, is_failure, effect_unknown| -> Result<_, String> {
            Ok(SettledToolReceipt {
                call_id: ToolCallId::new(id).ok_or(id)?,
                artifact_id: Some(ArtifactId::new(format!("art_{id}")).ok_or("art")?),
                tool: tool.to_owned(),
                arguments: args.to_owned(),
                arguments_preview: args.to_owned(),
                outcome_text: "status".to_owned(),
                exit_code: None,
                effect_unknown,
                is_failure,
            })
        };
        let receipts = vec![
            mk("c0", "edit_file", r#"{"Path":"actual.rs","Target":"other.rs","Replacement":"x"}"#, false, false)?,
            mk("c1", "read", r#"{"path":"src/main.rs"}"#, false, false)?,
            mk("c1b", "read", r#"{"path":"src/missing.rs"}"#, true, false)?,
            mk("c2", "edit", r#"{"file_path":"src/main.rs","old_str":"first
second","new_str":"changed",}"#, false, false)?,
            mk("c2b", "read", r#"{"path":"src/main.rs"}"#, false, false)?,
            mk("c3", "edit", r#"{"file_path":"src/denied.rs"}"#, true, false)?,
            mk("c4", "write", r#"{"path":"src/uncertain.rs"}"#, true, true)?,
            mk(
                "c4b",
                "patch",
                r#"{"operations":[{"op":"update","path":"src/partial_a.rs"},{"op":"update","path":"src/partial_b.rs"}]}"#,
                true,
                false,
            )?,
            mk(
                "c4c",
                "apply_patch",
                "{\"patch\":\"*** Begin Patch\\n*** Update File: src/ap_a.rs\\n*** Add File: src/ap_b.rs\\n@@\\n\"}",
                true,
                false,
            )?,
            mk(
                "c4d",
                "apply_patch",
                "{\"patch\":\"*** Begin Patch\\n*** Update File: src/move_src.rs\\n*** Move to: src/move_dst.rs\\n@@\\n\"}",
                true,
                false,
            )?,
            mk(
                "c4e",
                "apply_patch",
                "{\"patch\":\"*** Begin Patch\\n*** Update File: src/single_fail.rs\\n@@\\n\"}",
                true,
                false,
            )?,
            mk(
                "c5",
                "apply_patch",
                "{\"patch\":\"*** Begin Patch\\n*** Update File: src/lib.rs\\n*** Add File: bad\\u0007path.rs\\n@@\\n\"}",
                false,
                false,
            )?,
        ];
        assert_eq!(
            extract_active_files(&receipts),
            vec![
                ("actual.rs".to_owned(), FileRole::Edited),
                ("src/main.rs".to_owned(), FileRole::Edited),
                ("src/denied.rs".to_owned(), FileRole::EditAttemptFailed),
                ("src/uncertain.rs".to_owned(), FileRole::EditEffectUnknown),
                ("src/partial_a.rs".to_owned(), FileRole::EditEffectUnknown),
                ("src/partial_b.rs".to_owned(), FileRole::EditEffectUnknown),
                ("src/ap_a.rs".to_owned(), FileRole::EditEffectUnknown),
                ("src/ap_b.rs".to_owned(), FileRole::EditEffectUnknown),
                ("src/move_src.rs".to_owned(), FileRole::EditEffectUnknown),
                ("src/move_dst.rs".to_owned(), FileRole::EditEffectUnknown),
                ("src/single_fail.rs".to_owned(), FileRole::EditAttemptFailed),
                ("src/lib.rs".to_owned(), FileRole::Edited),
            ]
        );
        Ok(())
    }

    const FULL: CheckpointOptions = CheckpointOptions {
        max_bytes: MAX_CHECKPOINT_BYTES,
        tools: HistoryTools {
            history: true,
            read_history: true,
        },
    };
    const MINIMAL: CheckpointOptions = CheckpointOptions {
        max_bytes: MAX_MINIMAL_CHECKPOINT_BYTES,
        ..FULL
    };

    #[test]
    fn minimal_checkpoint_respects_utf8_byte_bound_and_prior_summary_note() {
        let objective = "é".repeat(400);
        let text = build_minimal_checkpoint(
            EventSeq::new(42),
            Some(&objective),
            MinimalCounts {
                settled: 10,
                artifacts: 6,
                failures: 2,
                omitted_calls: false,
            },
            Some(&PriorSummary::Text(String::new())),
            MINIMAL,
        );
        assert!(text.starts_with(FALLBACK_HEADING));
        assert!(text.contains("seq 42"));
        assert!(text.contains("Settled calls: 10 (artifacts: 6, failures: 2)"));
        assert!(text.contains("Prior summary omitted (minimal budget)."));
        assert!(text.contains("history({})"));
        assert!(text.len() <= MAX_MINIMAL_CHECKPOINT_BYTES);

        let bounded = build_minimal_checkpoint(
            EventSeq::new(88),
            Some("keep going"),
            MinimalCounts {
                settled: 32,
                artifacts: 12,
                failures: 3,
                omitted_calls: true,
            },
            None,
            CheckpointOptions {
                tools: HistoryTools::default(),
                ..MINIMAL
            },
        );
        assert!(
            bounded
                .contains("Newest 32 settled calls (earlier omitted; artifacts: 12, failures: 3)"),
            "{bounded}"
        );
        assert!(bounded.len() <= MAX_MINIMAL_CHECKPOINT_BYTES);
        assert!(!bounded.contains("history("));
    }

    #[test]
    fn section_budgets_prevent_long_file_lists_from_starving_failures_and_receipts(
    ) -> Result<(), String> {
        let mut out = String::new();
        write_header_and_objective(&mut out, EventSeq::new(99), Some("fix bug"), None);
        let prior = "Decision: keep API stable. ".repeat(80);
        append_prior_summary(
            &mut out,
            &prior,
            MAX_PRIOR_SUMMARY_BYTES,
            MAX_CHECKPOINT_BYTES,
        );
        let files: Vec<(String, FileRole)> = (0..16)
            .map(|i| {
                (
                    format!(
                        "crates/very/long/module/path/number_{i:02}/{}",
                        "a".repeat(120)
                    ),
                    FileRole::Inspected,
                )
            })
            .collect();
        append_active_files(
            &mut out,
            &files,
            MAX_ACTIVE_FILES_BYTES,
            MAX_CHECKPOINT_BYTES,
        );
        let fail_receipt = SettledToolReceipt {
            call_id: ToolCallId::new("call_sh_fail").ok_or("call")?,
            artifact_id: Some(ArtifactId::new("art_sh_fail").ok_or("art")?),
            tool: "shell".to_owned(),
            arguments: r#"{"command":"cargo test"}"#.to_owned(),
            arguments_preview: r#"{"command":"cargo test"}"#.to_owned(),
            outcome_text: "completed (exit 101), 4096 output bytes".to_owned(),
            exit_code: Some(101),
            effect_unknown: false,
            is_failure: true,
        };
        let failures = vec![&fail_receipt];
        append_failed_calls(&mut out, &failures, MAX_FAILURES_BYTES, FULL);
        let receipts = vec![fail_receipt.clone()];
        append_receipts(&mut out, &receipts, false, FULL);
        let restricted = CheckpointOptions {
            tools: HistoryTools::default(),
            ..FULL
        };
        let mut hidden = String::new();
        append_failed_calls(&mut hidden, &failures, MAX_FAILURES_BYTES, restricted);
        append_receipts(&mut hidden, &receipts, false, restricted);
        assert!(hidden.contains("artifact=art_sh_fail") && !hidden.contains("history("));
        assert!(restricted.tools.input_hint().is_empty());
        assert!(!FULL.tools.input_hint().is_empty());
        assert!(out.len() <= MAX_CHECKPOINT_BYTES);
        assert!(out.contains("### Prior Summary"));
        assert!(out.contains("[prior summary truncated:"));
        assert!(out.contains("additional files omitted)"));
        assert!(out.contains("### Failed Calls"));
        assert!(out.contains("completed (exit 101)"));
        assert!(out.contains("### Decayed Tool-Call Receipts"));
        assert!(out.contains("call=call_sh_fail artifact=art_sh_fail"));
        Ok(())
    }

    fn promote_test_msg(
        inbox: &mut Inbox,
        session: &SessionId,
        input: &MessageId,
        text: &str,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        use grapt_session::inbox::{AdmitRequest, PromoteScope};
        let admitted: grapt_types::EventId = format!("evt_admit_{}", input.as_str()).parse()?;
        let promoted: grapt_types::EventId = format!("evt_promote_{}", input.as_str()).parse()?;
        inbox.admit(AdmitRequest {
            event_id: &admitted,
            session,
            input,
            text,
            delivery: grapt_types::DeliveryMode::Queue,
            resume: true,
            created_ms: 1_700_000_000_000,
        })?;
        let _ = inbox.promote_next(
            session,
            PromoteScope::InputAtIdle,
            &mut || promoted.clone(),
            1_700_000_000_000,
        )?;
        Ok(inbox.promoted_input(session, input)?.seq)
    }

    fn seed_prior_compaction(
        inbox: &mut Inbox,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
        msg1: &MessageId,
        seq_p1: u64,
        prior_text: &str,
    ) -> Result<ArtifactId, Box<dyn std::error::Error>> {
        use grapt_store::artifact::{ArtifactKind, ArtifactStore, CaptureBound, Sensitivity};
        use grapt_store::write::AppendInput;
        use grapt_store::AggregateId;
        use grapt_types::{
            CompactionDescriptor, CompactionDescriptorParts, CompactionId, CompactionSummary,
            CompactionTrigger, ContextEpoch, ContextWindowId, EventId, EventVersion,
            NextRequestRef, RetainedHistory, RetentionPolicyVersion, StepNumber,
        };
        let bound = CaptureBound::new(64 * 1024, 4096).ok_or("bound")?;
        let capture = |text: &str| -> Result<grapt_types::ArtifactRef, Box<dyn std::error::Error>> {
            Ok(artifacts
                .capture(
                    std::io::Cursor::new(text.as_bytes()),
                    bound,
                    ArtifactKind::CapturedOutput,
                    Sensitivity::Ordinary,
                )?
                .reference()
                .clone())
        };
        let cmp1_id = CompactionId::new("cmp_chain_1").ok_or("cmp")?;
        let sel_ref = capture(
            &crate::continuation::retained::Selection {
                session: session.clone(),
                input: msg1.clone(),
                compaction: cmp1_id.clone(),
                from: seq_p1,
                source_head: seq_p1,
                preserved_prefix_until: None,
                admission: None,
                server: None,
                summary_plan: Some(crate::continuation::retained::SummaryPlan::Warm),
            }
            .encode()
            .to_string(),
        )?;
        let sum_ref = capture(prior_text)?;
        let id = sum_ref.id().clone();
        let descriptor = CompactionDescriptor::new(CompactionDescriptorParts {
            id: cmp1_id,
            source_session: session.clone(),
            source_epoch: ContextEpoch::FIRST,
            target_window: ContextWindowId::new("cwn_ch_1").ok_or("cwn")?,
            target_epoch: ContextEpoch::new(1),
            trigger: CompactionTrigger::PolicyThreshold,
            retention_policy: RetentionPolicyVersion::new(
                crate::continuation::retained::LEGACY_ORIGINAL_USERS_POLICY,
            )
            .ok_or("policy")?,
            summary: CompactionSummary::ClientReadable { artifact: sum_ref },
            retained: RetainedHistory::DeterministicSelection {
                descriptor: sel_ref.clone(),
            },
            baseline: sel_ref.clone(),
            next_request: NextRequestRef::new(StepNumber::new(1).ok_or("step")?, sel_ref),
        })
        .map_err(|e| format!("{e:?}"))?;
        let aggregate = AggregateId::Session(session.clone());
        let writer = inbox.store().fencing_token(&aggregate)?;
        let cmp_evt: EventId = "evt_ch_cmp1".parse()?;
        let data = grapt_store::event::session_compaction::encode(&descriptor);
        let (_, pending) = inbox.store_mut().append(
            AppendInput {
                id: &cmp_evt,
                aggregate,
                writer,
                kind_name: "session.compaction.ended",
                version: EventVersion::new(2).ok_or("ver")?,
                created_ms: 1_700_000_000_000,
                data: &data,
            },
            &mut [],
        )?;
        pending.discard();
        Ok(id)
    }

    #[test]
    fn chained_compaction_carries_prior_summary_forward_and_notes_minimal_omission(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let artifacts = FilesystemArtifactStore::open(
            dir.path(),
            b"test-key".to_vec(),
            Box::new(FixedClock(1_700_000_000_000)),
        )?;
        let mut store = grapt_store::write::EventStore::open_in_memory()?;
        let session: SessionId = "ses_chain_fb".parse()?;
        store.elect_writer(&grapt_store::AggregateId::Session(session.clone()))?;
        let mut inbox = Inbox::new(store)?;
        let msg1: MessageId = "msg_chain_1".parse()?;
        let msg2: MessageId = "msg_chain_2".parse()?;
        let seq_p1 = promote_test_msg(&mut inbox, &session, &msg1, "Refactor parser cleanly")?;
        let prior_text = "Decision: keep wire format v2; Next: update parser.rs tests.";
        let prior_id =
            seed_prior_compaction(&mut inbox, &artifacts, &session, &msg1, seq_p1, prior_text)?;
        let seq_p2 = promote_test_msg(&mut inbox, &session, &msg2, "continue")?;

        let full = build_checkpoint(
            &inbox,
            &artifacts,
            &StubHost,
            &session,
            &msg2,
            EventSeq::new(seq_p2),
            FULL,
        )?;
        assert!(full.contains("### Prior Summary"), "{full}");
        assert!(full.contains(prior_text), "{full}");
        assert!(full.contains("Refactor parser cleanly"), "{full}");
        assert!(full.len() <= MAX_CHECKPOINT_BYTES);

        let minimal = build_checkpoint(
            &inbox,
            &artifacts,
            &StubHost,
            &session,
            &msg2,
            EventSeq::new(seq_p2),
            MINIMAL,
        )?;
        assert!(minimal.len() <= MAX_MINIMAL_CHECKPOINT_BYTES);
        // Damage only the summary, leaving the selection and lineage intact.
        let id = prior_id.as_str();
        let object = dir
            .path()
            .join("objects")
            .join(id.get(..2).ok_or("shard")?)
            .join(id);
        assert_eq!(std::fs::read_to_string(&object)?, prior_text);
        std::fs::write(object, b"corrupt")?;
        assert!(matches!(
            build_checkpoint(
                &inbox,
                &artifacts,
                &StubHost,
                &session,
                &msg2,
                EventSeq::new(seq_p2),
                FULL
            ),
            Err(DeterministicFallbackError::PriorSummary(
                RetainedError::ArtifactUnreadable(_)
            ))
        ));
        assert!(
            minimal.contains("Prior summary omitted (minimal budget)."),
            "{minimal}"
        );
        Ok(())
    }

    #[test]
    fn extracts_patch_operations_and_apply_patch_move_to_paths() -> Result<(), String> {
        let mk = |id, tool: &str, args: &str| -> Result<SettledToolReceipt, String> {
            Ok(SettledToolReceipt {
                call_id: ToolCallId::new(id).ok_or(id)?,
                artifact_id: None,
                tool: tool.to_owned(),
                arguments: args.to_owned(),
                arguments_preview: args.to_owned(),
                outcome_text: "completed".to_owned(),
                exit_code: None,
                effect_unknown: false,
                is_failure: false,
            })
        };
        let receipts = vec![
            mk("c1", "read", r#"{"path":"src/a.rs"}"#)?,
            mk(
                "c2",
                "patch",
                "{\"operations\":[{\"op\":\"update\",\"path\":\"src/a.rs\"},{\"op\":\"create\",\"path\":\"src/only_patched.rs\"},{\"op\":\"rename\",\"from\":\"src/old.rs\",\"to\":\"src/new.rs\"},{\"op\":\"update\",\"path\":\"bad\\u0007.rs\"}]}",
            )?,
            mk(
                "c3",
                "apply_patch",
                "{\"patch\":\"*** Begin Patch\\n*** Update File: src/lib.rs\\n*** Move to: src/core.rs\\n*** Move to: bad\\u0007move.rs\\n@@\\n\"}",
            )?,
        ];
        assert_eq!(
            extract_active_files(&receipts),
            vec![
                ("src/a.rs".to_owned(), FileRole::Edited),
                ("src/only_patched.rs".to_owned(), FileRole::Edited),
                ("src/old.rs".to_owned(), FileRole::Edited),
                ("src/new.rs".to_owned(), FileRole::Edited),
                ("src/lib.rs".to_owned(), FileRole::Edited),
                ("src/core.rs".to_owned(), FileRole::Edited),
            ]
        );
        Ok(())
    }

    struct CommitSpec<'a> {
        input: &'a MessageId,
        seq: u64,
        epoch: u64,
        text: &'a str,
        is_fallback: bool,
    }

    fn commit_text_compaction(
        inbox: &mut Inbox,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
        spec: CommitSpec<'_>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use grapt_store::artifact::{ArtifactKind, ArtifactStore, CaptureBound, Sensitivity};
        use grapt_store::write::AppendInput;
        use grapt_store::AggregateId;
        use grapt_types::{
            CompactionDescriptor, CompactionDescriptorParts, CompactionId, CompactionSummary,
            CompactionTrigger, ContextEpoch, ContextWindowId, EventId, EventVersion,
            NextRequestRef, RetainedHistory, RetentionPolicyVersion, StepNumber,
        };
        let CommitSpec {
            input,
            seq,
            epoch,
            text,
            is_fallback,
        } = spec;
        let bound = CaptureBound::new(64 * 1024, 4096).ok_or("bound")?;
        let capture = |s: &str| -> Result<grapt_types::ArtifactRef, Box<dyn std::error::Error>> {
            Ok(artifacts
                .capture(
                    std::io::Cursor::new(s.as_bytes()),
                    bound,
                    ArtifactKind::CapturedOutput,
                    Sensitivity::Ordinary,
                )?
                .reference()
                .clone())
        };
        let cid = CompactionId::new(format!("cmp_chain3_{epoch}")).ok_or("cmp")?;
        let (summary_plan, policy_name) = if is_fallback {
            (
                crate::continuation::retained::SummaryPlan::DeterministicFallback,
                crate::continuation::retained::DETERMINISTIC_FALLBACK_RETENTION_POLICY,
            )
        } else {
            (
                crate::continuation::retained::SummaryPlan::Warm,
                crate::continuation::retained::LEGACY_ORIGINAL_USERS_POLICY,
            )
        };
        let sel_ref = capture(
            &crate::continuation::retained::Selection {
                session: session.clone(),
                input: input.clone(),
                compaction: cid.clone(),
                from: seq,
                source_head: seq,
                preserved_prefix_until: None,
                admission: None,
                server: None,
                summary_plan: Some(summary_plan),
            }
            .encode()
            .to_string(),
        )?;
        let sum_ref = capture(text)?;
        let desc = CompactionDescriptor::new(CompactionDescriptorParts {
            id: cid,
            source_session: session.clone(),
            source_epoch: ContextEpoch::new(epoch - 1),
            target_window: ContextWindowId::new(format!("cwn_chain3_{epoch}")).ok_or("cwn")?,
            target_epoch: ContextEpoch::new(epoch),
            trigger: CompactionTrigger::PolicyThreshold,
            retention_policy: RetentionPolicyVersion::new(policy_name).ok_or("policy")?,
            summary: CompactionSummary::ClientReadable { artifact: sum_ref },
            retained: RetainedHistory::DeterministicSelection {
                descriptor: sel_ref.clone(),
            },
            baseline: sel_ref.clone(),
            next_request: NextRequestRef::new(StepNumber::new(1).ok_or("step")?, sel_ref),
        })
        .map_err(|e| format!("{e:?}"))?;
        let aggregate = AggregateId::Session(session.clone());
        let writer = inbox.store().fencing_token(&aggregate)?;
        let evt: EventId = format!("evt_ch3_cmp_{epoch}").parse()?;
        let data = grapt_store::event::session_compaction::encode(&desc);
        let (_, pending) = inbox.store_mut().append(
            AppendInput {
                id: &evt,
                aggregate,
                writer,
                kind_name: "session.compaction.ended",
                version: EventVersion::new(2).ok_or("ver")?,
                created_ms: 1_700_000_000_000 + epoch as i64,
                data: &data,
            },
            &mut [],
        )?;
        pending.discard();
        Ok(())
    }

    #[test]
    fn chained_three_fallbacks_preserve_original_model_summary_intact(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let artifacts = FilesystemArtifactStore::open(
            dir.path(),
            b"test-key".to_vec(),
            Box::new(FixedClock(1_700_000_000_000)),
        )?;
        let mut store = grapt_store::write::EventStore::open_in_memory()?;
        let session: SessionId = "ses_chain3_fb".parse()?;
        store.elect_writer(&grapt_store::AggregateId::Session(session.clone()))?;
        let mut inbox = Inbox::new(store)?;

        let long_obj = format!("Primary objective: {}", "A".repeat(400));
        let msg1: MessageId = "msg_ch3_1".parse()?;
        let seq1 = promote_test_msg(&mut inbox, &session, &msg1, &long_obj)?;
        let original_summary = "Decision: preserve wire v2 ABI.\n\n### State\n- Parser v2 green.\n\n### Open items\n- Finish migration tests.";
        commit_text_compaction(
            &mut inbox,
            &artifacts,
            &session,
            CommitSpec {
                input: &msg1,
                seq: seq1,
                epoch: 1,
                text: original_summary,
                is_fallback: false,
            },
        )?;

        let mut last_checkpoint = String::new();
        for round in 2u64..=4 {
            let msg: MessageId = format!("msg_ch3_{round}").parse()?;
            let text = format!("Long follow-up instruction {round}: {}", "B".repeat(400));
            let seq = promote_test_msg(&mut inbox, &session, &msg, &text)?;
            let ckpt = build_checkpoint(
                &inbox,
                &artifacts,
                &StubHost,
                &session,
                &msg,
                EventSeq::new(seq),
                FULL,
            )?;
            assert!(ckpt.contains(original_summary), "round {round}: {ckpt}");
            assert!(ckpt.contains("### State"), "round {round}: {ckpt}");
            assert!(ckpt.contains("### Open items"), "round {round}: {ckpt}");
            assert_eq!(
                ckpt.matches(FALLBACK_HEADING).count(),
                1,
                "nested header on round {round}"
            );
            commit_text_compaction(
                &mut inbox,
                &artifacts,
                &session,
                CommitSpec {
                    input: &msg,
                    seq,
                    epoch: round,
                    text: &ckpt,
                    is_fallback: true,
                },
            )?;
            last_checkpoint = ckpt;
        }
        assert!(last_checkpoint.contains("### Prior Summary"));
        assert!(last_checkpoint.contains(original_summary));
        assert!(last_checkpoint.contains("### State"));
        assert!(last_checkpoint.contains("### Open items"));
        assert_eq!(
            unwrap_prior_summary(&format!("{FALLBACK_HEADING}\nno prior\n"), true),
            None
        );
        // Model-written summary with subheadings stops only at generated checkpoint delimiters.
        let synthetic_fallback = format!(
            "{FALLBACK_HEADING}\nintro\n\n### Prior Summary\n{original_summary}\n\n### Active Files & Edits\n- src/lib.rs (edited)\n"
        );
        assert_eq!(
            unwrap_prior_summary(&synthetic_fallback, true).as_deref(),
            Some(original_summary)
        );
        // Non-fallback provenance is never stripped even if text starts with FALLBACK_HEADING.
        let model_literal = format!("{FALLBACK_HEADING}\nuser discussed this heading");
        assert_eq!(
            unwrap_prior_summary(&model_literal, false).as_deref(),
            Some(model_literal.as_str())
        );
        let opaque_min = build_minimal_checkpoint(
            EventSeq::new(10),
            Some("obj"),
            MinimalCounts {
                settled: 2,
                artifacts: 1,
                failures: 0,
                omitted_calls: false,
            },
            Some(&PriorSummary::ProviderOpaque),
            MINIMAL,
        );
        assert!(opaque_min.contains("Prior provider-managed summary omitted (opaque)."));
        Ok(())
    }
}
