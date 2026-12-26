//! Deterministic facts retained beside a model-written compaction summary.
//!
//! A summary is lossy and model-written. These facts are derived only from
//! durable history before the retained cut, so a restart reproduces them byte
//! for byte and their accuracy does not depend on the summarizer: the user's
//! own earlier inputs, verbatim, and how each recent settled tool call ended.
//! Summary generation and this retention stay separate owners of their text.

use std::fmt::Write as _;

use grapt_provider::ToolName;
use grapt_session::inbox::Inbox;
use grapt_store::artifact::{ArtifactStore, FilesystemArtifactStore, ReadBudget};
use grapt_store::event::session_tool_terminal::{self, StoredTerminal};
use grapt_store::write::EventStore;
use grapt_types::{ArtifactId, ArtifactRef, MessageId, SessionId, ToolCallId, ToolTerminalOutcome};

use crate::continuation::output_bounding::is_shell_tool;
use crate::continuation::reused::{ReusedCalls, ReusedCallsError};
use crate::continuation::rows::{BoundedWindow, WindowError, MAX_CONTINUATION_ROWS};
use crate::continuation::tool_history;
use crate::continuation::tool_outputs::ToolOutputFormatHost;

const MAX_USER_BYTES: usize = 16 * 1024;
/// The share of [`MAX_USER_BYTES`] the first earlier input always keeps: it
/// is the task the Session began with, and newer inputs as long as C04's
/// 24.7 KB archive prompts crowded it out entirely.
const FIRST_INPUT_BYTES: usize = MAX_USER_BYTES / 2;
const MAX_LEDGER_CALLS: usize = 32;
const MAX_ARGUMENT_PREVIEW: usize = 256;
const EXIT_CODE_PROBE_BYTES: u64 = 9 * 1024;
const HEAD_PROBE_BYTES: usize = 512;
const MAX_EXIT_CODE_CHUNK_BYTES: u64 = 256 * 1024;
const HOOK_ANNOTATION_SEPARATOR: &str = "\n\n[Lifecycle hook annotations]\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellStatus {
    Exited(i64),
    Signaled,
}

mod labels {
    pub const FACTS_LABEL: &str = "[Harness-retained facts from durable history before the continuation summary. These are exact records, not model-written. Earlier user inputs are quoted verbatim, oldest first; the current user input remains authoritative.]\n";
}

#[cfg(any(test, feature = "testkit"))]
pub use labels::FACTS_LABEL;
#[cfg(not(any(test, feature = "testkit")))]
use labels::FACTS_LABEL;

/// The facts for history before `until`, or `None` when there are none.
pub fn retained_facts<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    session: &SessionId,
    current: &MessageId,
    until: grapt_types::EventSeq,
) -> Result<Option<String>, RetainedFactsError> {
    let mut facts = String::new();
    user_inputs(inbox, artifacts, session, current, until, &mut facts)?;
    tool_ledger(
        inbox.store(),
        artifacts,
        host,
        session,
        None,
        until,
        &mut facts,
    )?;
    Ok((!facts.is_empty()).then(|| format!("{FACTS_LABEL}{facts}")))
}

fn user_inputs<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    current: &MessageId,
    until: grapt_types::EventSeq,
    facts: &mut String,
) -> Result<(), RetainedFactsError> {
    let users = match inbox.promoted_messages_window(session, until, MAX_CONTINUATION_ROWS) {
        Ok(users) => users,
        Err(grapt_session::inbox::InboxError::PromotedPageTooLong { .. }) => {
            facts.push_str(
                "Earlier user inputs exceed the retained bound; only the summary carries them.\n",
            );
            return Ok(());
        }
        Err(error) => return Err(RetainedFactsError::EarlierInputsUnreadable(error)),
    };
    let mut users = users
        .into_iter()
        .filter(|user| {
            user.kind == grapt_session::inbox::PromotedInputKind::User && &user.input != current
        })
        .collect::<Vec<_>>();
    for user in &mut users {
        super::user_input::omit_failed_input(inbox, artifacts, session, current, user)?;
    }
    let Some((first, later)) = users.split_first() else {
        return Ok(());
    };
    // The first input within its share, then later ones newest first until
    // the bound, printed oldest first.
    let first = quote(&first.text, FIRST_INPUT_BYTES)?;
    let mut remaining = MAX_USER_BYTES - first.as_ref().map_or(0, String::len);
    let mut kept = Vec::new();
    for user in later.iter().rev() {
        let Some(quoted) = quote(&user.text, remaining)? else {
            break;
        };
        remaining -= quoted.len();
        kept.push(quoted);
    }
    let _ = writeln!(
        facts,
        "Earlier user inputs ({} of {}, oldest first):",
        kept.len() + usize::from(first.is_some()),
        users.len()
    );
    if let Some(first) = first {
        facts.push_str("- ");
        facts.push_str(&first);
        facts.push('\n');
    }
    let omitted = later.len() - kept.len();
    if omitted > 0 {
        let _ = writeln!(
            facts,
            "- ({omitted} later inputs omitted by the retained bound)"
        );
    }
    for quoted in kept.iter().rev() {
        facts.push_str("- ");
        facts.push_str(quoted);
        facts.push('\n');
    }
    Ok(())
}

/// A JSON string literal of `text`, cut at a character boundary when it does
/// not fit `limit` bytes, or `None` when not even a marker fits.
fn quote(text: &str, limit: usize) -> Result<Option<String>, RetainedFactsError> {
    let encode = |text: &str| serde_json::to_string(text).map_err(RetainedFactsError::EncodeQuote);
    let whole = encode(text)?;
    if whole.len() <= limit {
        return Ok(Some(whole));
    }
    // The longest character-safe prefix whose ESCAPED form, its quotes and
    // the widest marker fit: one pass, measured as JSON writes it. Shrinking
    // by the escaped excess in raw bytes could overshoot to nothing when
    // escapes expand the text (review FB-H1).
    let widest = format!(" (first {0} of {0} bytes)", text.len()).len();
    let Some(room) = limit.checked_sub(widest + 2) else {
        return Ok(None);
    };
    let mut escaped = 0usize;
    let mut end = 0usize;
    for (index, character) in text.char_indices() {
        escaped += escaped_len(character);
        if escaped > room {
            break;
        }
        end = index + character.len_utf8();
    }
    if end == 0 {
        return Ok(None);
    }
    let marked = format!(
        "{} (first {end} of {} bytes)",
        encode(&text[..end])?,
        text.len()
    );
    Ok((marked.len() <= limit).then_some(marked))
}

/// The bytes `character` takes inside a JSON string as serde_json writes it.
pub(super) fn escaped_len(character: char) -> usize {
    match character {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        control if u32::from(control) < 0x20 => 6,
        other => other.len_utf8(),
    }
}

/// One deterministically decayed factual receipt for a settled tool call before
/// a compaction boundary. Carries `call_id` and durable `artifact_id` (when
/// present) so the model can recover exact raw output on demand via `history`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledToolReceipt {
    pub call_id: ToolCallId,
    pub artifact_id: Option<ArtifactId>,
    pub tool: String,
    pub arguments: String,
    pub arguments_preview: String,
    pub outcome_text: String,
    pub exit_code: Option<i64>,
    pub effect_unknown: bool,
    pub is_failure: bool,
}

impl SettledToolReceipt {
    /// Render one compact, single-line deterministic markdown bullet carrying
    /// `call_id`, `artifact_id` (when present), tool name, concise
    /// target/outcome, and exact on-demand `history(...)` recovery arguments.
    pub fn format_line(&self) -> String {
        let tool = sanitize_inline(&self.tool);
        let clean_preview = sanitize_inline(&self.arguments_preview);
        let preview = if clean_preview.is_empty() {
            String::new()
        } else {
            format!(" {clean_preview}")
        };
        let outcome_text = sanitize_inline(&self.outcome_text);
        let call = self.call_id.as_str();
        let call_display = sanitize_inline(call);
        match &self.artifact_id {
            Some(artifact) => {
                let art = artifact.as_str();
                let art_display = sanitize_inline(art);
                let call_json = serde_json::json!(call);
                let art_json = serde_json::json!(art);
                format!(
                    "- [call={call_display} artifact={art_display}] {tool}{preview} -> {outcome_text} — recover with history({{\"call\":{call_json},\"artifact\":{art_json}}})"
                )
            }
            None => format!("- [call={call_display}] {tool}{preview} -> {outcome_text}"),
        }
    }
}

/// Collect up to `MAX_LEDGER_CALLS` newest settled tool receipts before `until`
/// in chronological (oldest-first) order, plus whether earlier calls were omitted.
pub fn collect_tool_receipts(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    session: &SessionId,
    until: grapt_types::EventSeq,
) -> Result<(Vec<SettledToolReceipt>, bool), RetainedFactsError> {
    let terminals = model_terminals(store, session, None, until, MAX_LEDGER_CALLS + 1)?;
    if terminals.is_empty() {
        return Ok((Vec::new(), false));
    }
    let omitted = terminals.len() > MAX_LEDGER_CALLS;
    let reused = ReusedCalls::read(store, session)?;
    let mut receipts = Vec::with_capacity(terminals.len().min(MAX_LEDGER_CALLS));
    for (seq, fact) in terminals.iter().take(MAX_LEDGER_CALLS).rev() {
        let call_id = reused.label(fact.call(), *seq);
        let (tool, arguments) = match called(store, artifacts, host, session, &call_id, until)? {
            Some((tool, arguments)) => (tool, arguments),
            None => ("unknown tool".to_owned(), String::new()),
        };
        let arguments_preview = sanitize_receipt_preview(&arguments);
        let artifact_ref = terminal_artifact_ref(fact.outcome());
        let shell_status = artifact_ref
            .filter(|_| is_shell_tool(&tool))
            .and_then(|reference| probe_shell_status(artifacts, reference));
        let exit_code = match shell_status {
            Some(ShellStatus::Exited(code)) => Some(code),
            Some(ShellStatus::Signaled) | None => None,
        };
        let outcome_text = receipt_outcome(fact.outcome(), shell_status);
        let effect_unknown = matches!(
            fact.outcome(),
            ToolTerminalOutcome::Failed {
                reason: grapt_types::ToolFailureReason::EffectUnknown,
                ..
            }
        );
        let is_failure = !matches!(fact.outcome(), ToolTerminalOutcome::Completed { .. })
            || match shell_status {
                Some(ShellStatus::Exited(code)) => code != 0,
                Some(ShellStatus::Signaled) => true,
                None => false,
            };
        receipts.push(SettledToolReceipt {
            call_id,
            artifact_id: artifact_ref.map(|reference| reference.id().clone()),
            tool,
            arguments,
            arguments_preview,
            outcome_text,
            exit_code,
            effect_unknown,
            is_failure,
        });
    }
    Ok((receipts, omitted))
}

pub fn tool_ledger(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    session: &SessionId,
    from_seq: Option<grapt_types::EventSeq>,
    until: grapt_types::EventSeq,
    facts: &mut String,
) -> Result<(), RetainedFactsError> {
    let after = from_seq
        .and_then(|seq| seq.value().checked_sub(1))
        .map(grapt_types::EventSeq::new);
    let terminals = model_terminals(store, session, after, until, MAX_LEDGER_CALLS + 1)?;
    if terminals.is_empty() {
        return Ok(());
    }
    let omitted = terminals.len() > MAX_LEDGER_CALLS;
    let _ = writeln!(
        facts,
        "Settled tool calls ({}newest {}, oldest first):",
        if omitted {
            "earlier calls omitted; "
        } else {
            ""
        },
        terminals.len().min(MAX_LEDGER_CALLS)
    );
    for (_, fact) in terminals.iter().take(MAX_LEDGER_CALLS).rev() {
        let (tool, arguments) = match called(store, artifacts, host, session, fact.call(), until)? {
            Some((tool, arguments)) => (tool, preview(&arguments)),
            None => ("unknown tool".to_owned(), String::new()),
        };
        let _ = writeln!(facts, "- {tool} {arguments} -> {}", outcome(fact.outcome()));
    }
    Ok(())
}

/// The recorded tool name and exact arguments of one call before `until`.
pub(super) fn called(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    session: &SessionId,
    call: &ToolCallId,
    until: grapt_types::EventSeq,
) -> Result<Option<(String, String)>, RetainedFactsError> {
    let window = BoundedWindow {
        from: None,
        until: Some(until),
        max_rows: MAX_CONTINUATION_ROWS,
    };
    Ok(
        tool_history::stored_calls_for(store, session, artifacts, host, window, Some(call), None)?
            .into_iter()
            .next()
            .map(|call| {
                (
                    call.tool
                        .as_ref()
                        .map_or("unknown tool", ToolName::as_str)
                        .to_owned(),
                    call.arguments.as_str().to_owned(),
                )
            }),
    )
}

pub(super) fn preview(arguments: &str) -> String {
    if arguments.len() <= MAX_ARGUMENT_PREVIEW {
        return arguments.to_owned();
    }
    let mut end = MAX_ARGUMENT_PREVIEW;
    while !arguments.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... ({} bytes)", &arguments[..end], arguments.len())
}

/// Collapse newlines and whitespace and strip control characters so receipt
/// fields remain strictly single-line markdown bullets.
fn sanitize_inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_ws = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = true;
        } else if !ch.is_control() {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.truncate(out.trim_end().len());
    out
}

fn sanitize_receipt_preview(arguments: &str) -> String {
    let clean = sanitize_inline(arguments);
    if clean.len() <= MAX_ARGUMENT_PREVIEW {
        return clean;
    }
    let mut end = MAX_ARGUMENT_PREVIEW;
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... ({} bytes)", &clean[..end], arguments.len())
}

fn terminal_artifact_ref(outcome: &ToolTerminalOutcome) -> Option<&ArtifactRef> {
    match outcome {
        ToolTerminalOutcome::Completed { output } => output.as_ref().map(|a| a.reference()),
        ToolTerminalOutcome::Failed { detail, .. } => detail.as_ref().map(|a| a.reference()),
        ToolTerminalOutcome::Cancelled { .. } | ToolTerminalOutcome::ResultMissing => None,
    }
}

/// Bounded chunk-aligned O(1) probe of a shell output artifact's closing status
/// footer (unwrapping `Receipt::output` JSON envelopes and checking chunk 0 for
/// JSON terminal envelopes) to surface exit or signal status in decayed
/// receipts without violating artifact chunk-alignment or budget contracts.
fn probe_shell_status(
    artifacts: &FilesystemArtifactStore,
    reference: &ArtifactRef,
) -> Option<ShellStatus> {
    let len = reference.length();
    if len == 0 {
        return None;
    }
    let meta = artifacts.stat(reference.id()).ok()?;
    let chunk_size = meta.chunk_size();
    if chunk_size == 0 || chunk_size > MAX_EXIT_CODE_CHUNK_BYTES {
        return None;
    }
    let budget = ReadBudget::new(chunk_size)?;
    let last_offset = ((len - 1) / chunk_size) * chunk_size;
    let tail_page = artifacts.fetch(reference, last_offset, budget).ok()?;
    let tail_bytes = tail_page.bytes();
    let probe_len = usize::try_from(EXIT_CODE_PROBE_BYTES).unwrap_or(9 * 1024);

    if last_offset == 0 {
        return probe_single_chunk_shell_status(tail_bytes, probe_len);
    }

    let seam_buf;
    let tail_window = if tail_bytes.len() < probe_len {
        let prev_offset = last_offset - chunk_size;
        if let Ok(prev_page) = artifacts.fetch(reference, prev_offset, budget) {
            let prev_bytes = prev_page.bytes();
            let need = probe_len - tail_bytes.len();
            let prev_start = prev_bytes.len().saturating_sub(need);
            let mut combined = Vec::with_capacity(probe_len);
            combined.extend_from_slice(&prev_bytes[prev_start..]);
            combined.extend_from_slice(tail_bytes);
            seam_buf = combined;
            tail_utf8_slice(&seam_buf, probe_len)
        } else {
            tail_utf8_slice(tail_bytes, probe_len)
        }
    } else {
        tail_utf8_slice(tail_bytes, probe_len)
    };
    let tail_text = String::from_utf8_lossy(tail_window);
    if let Some(status) = parse_shell_status_footer(&tail_text) {
        return Some(status);
    }
    let head_page = artifacts.fetch(reference, 0, budget).ok()?;
    let head_bytes = head_page.bytes();
    let head_end = head_bytes.len().min(HEAD_PROBE_BYTES);
    let head_text = String::from_utf8_lossy(&head_bytes[..head_end]);
    if head_text.trim_start().starts_with('{') {
        if let Some(code) = parse_exit_code_json_head(&head_text) {
            return Some(ShellStatus::Exited(code));
        }
        if let Some(decoded) = unwrap_json_output_tail(strip_valid_hook_annotations(&tail_text)) {
            if let Some(status) = parse_shell_status_footer(&decoded) {
                return Some(status);
            }
        }
    }
    None
}

fn probe_single_chunk_shell_status(bytes: &[u8], probe_len: usize) -> Option<ShellStatus> {
    let full_text = String::from_utf8_lossy(bytes);
    let stripped = strip_valid_hook_annotations(&full_text);
    if stripped.trim_start().starts_with('{') {
        if let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(stripped)
        {
            if let Some(code) = map.get("exit_code").and_then(serde_json::Value::as_i64) {
                return Some(ShellStatus::Exited(code));
            }
            return map
                .get("output")
                .and_then(serde_json::Value::as_str)
                .and_then(parse_shell_status_footer);
        }
    }
    let tail_text = String::from_utf8_lossy(tail_utf8_slice(bytes, probe_len));
    if let Some(status) = parse_shell_status_footer(&tail_text) {
        return Some(status);
    }
    let head_end = bytes.len().min(HEAD_PROBE_BYTES);
    let head_text = String::from_utf8_lossy(&bytes[..head_end]);
    parse_exit_code_json_head(&head_text).map(ShellStatus::Exited)
}

fn unwrap_json_output_tail(stripped: &str) -> Option<String> {
    let before_brace = stripped.trim_end().strip_suffix('}')?.trim_end();
    let before_output_end = before_brace
        .strip_suffix(r#","ran":true"#)
        .or_else(|| before_brace.strip_suffix(r#","ran":false"#))
        .or_else(|| before_brace.strip_suffix(r#","ran":null"#))
        .unwrap_or(before_brace)
        .trim_end();
    let raw_body = before_output_end.strip_suffix('"')?;
    let bytes = raw_body.as_bytes();
    let mut start = 0usize;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        if bytes[i] == b'"' && count_preceding_backslashes(bytes, i).is_multiple_of(2) {
            start = i + 1;
            break;
        }
    }
    while start < raw_body.len() && !raw_body.is_char_boundary(start) {
        start += 1;
    }
    if start > 0
        && start < raw_body.len()
        && !count_preceding_backslashes(bytes, start).is_multiple_of(2)
    {
        start += 1;
    }
    // If the 9 KiB tail cut landed mid-escape at `start == 0` (e.g. `\\:` cut to `\:`
    // or `\uXXXX` cut to an incomplete escape), advance up to 6 bytes to the first valid decode.
    for delta in 0..=6 {
        let pos = start.saturating_add(delta);
        if pos > raw_body.len() || !raw_body.is_char_boundary(pos) {
            continue;
        }
        let candidate = format!("\"{}\"", &raw_body[pos..]);
        if let Ok(decoded) = serde_json::from_str::<String>(&candidate) {
            return Some(decoded);
        }
    }
    None
}

fn count_preceding_backslashes(bytes: &[u8], idx: usize) -> usize {
    let mut count = 0;
    let mut pos = idx;
    while pos > 0 && bytes[pos - 1] == b'\\' {
        count += 1;
        pos -= 1;
    }
    count
}

fn tail_utf8_slice(bytes: &[u8], max_bytes: usize) -> &[u8] {
    let mut start = bytes.len().saturating_sub(max_bytes);
    while start < bytes.len() && (bytes[start] & 0xC0) == 0x80 {
        start += 1;
    }
    &bytes[start..]
}

/// Strip a trailing `\n\n[Lifecycle hook annotations]\n<json-string-array>`
/// suffix ONLY when the suffix parses as a valid JSON `Vec<String>`, so stdout
/// spoofing `[Lifecycle hook annotations]` cannot mask a real closing footer.
fn strip_valid_hook_annotations(text: &str) -> &str {
    let Some((before, after)) = text.rsplit_once(HOOK_ANNOTATION_SEPARATOR) else {
        return text;
    };
    if serde_json::from_str::<Vec<String>>(after.trim()).is_ok() {
        before
    } else {
        text
    }
}

/// Inspect ONLY the authoritative closing status footer (after stripping any
/// valid trailing `[Lifecycle hook annotations]` JSON string array) so earlier
/// stdout lines printing e.g. `Exit code: 0` cannot mask signal termination or
/// nonzero exit.
fn parse_shell_status_footer(text: &str) -> Option<ShellStatus> {
    let body = strip_valid_hook_annotations(text);
    let last_line = body
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    if let Some(rest) = last_line.strip_prefix("Command exited with code ") {
        return rest
            .strip_suffix('.')
            .and_then(|s| s.parse::<i64>().ok())
            .map(ShellStatus::Exited);
    }
    if last_line.starts_with("Command terminated by signal")
        || last_line.starts_with("Command killed by signal")
        || last_line.starts_with("terminated by signal")
        || last_line.starts_with("killed by signal")
    {
        return Some(ShellStatus::Signaled);
    }
    if let Some(rest) = last_line.strip_prefix("Exit code: ") {
        return rest.trim().parse::<i64>().ok().map(ShellStatus::Exited);
    }
    None
}

fn parse_exit_code_json_head(text: &str) -> Option<i64> {
    let trimmed = text.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let marker = "\"exit_code\":";
    let start = trimmed.find(marker)? + marker.len();
    let rest = trimmed[start..].trim_start();
    let digits_len = rest
        .bytes()
        .enumerate()
        .take_while(|(i, b)| (*i == 0 && *b == b'-') || b.is_ascii_digit())
        .count();
    (digits_len > 0)
        .then(|| rest[..digits_len].parse::<i64>().ok())
        .flatten()
}

fn outcome(outcome: &ToolTerminalOutcome) -> String {
    match outcome {
        ToolTerminalOutcome::Completed {
            output: Some(output),
        } => {
            format!("completed, {} output bytes", output.reference().length())
        }
        ToolTerminalOutcome::Completed { output: None } => "completed, no output".to_owned(),
        ToolTerminalOutcome::Failed {
            reason: grapt_types::ToolFailureReason::EffectUnknown,
            ..
        } => "effect state unknown; verify before repeating it".to_owned(),
        ToolTerminalOutcome::Failed { reason, .. } => format!("failed ({reason:?})"),
        ToolTerminalOutcome::Cancelled { by } => format!("cancelled ({by:?})"),
        ToolTerminalOutcome::ResultMissing => "result missing".to_owned(),
    }
}

fn receipt_outcome(outcome: &ToolTerminalOutcome, status: Option<ShellStatus>) -> String {
    match outcome {
        ToolTerminalOutcome::Completed {
            output: Some(output),
        } => match status {
            Some(ShellStatus::Exited(code)) => format!(
                "completed (exit {code}), {} output bytes",
                output.reference().length()
            ),
            Some(ShellStatus::Signaled) => format!(
                "completed (terminated by signal), {} output bytes",
                output.reference().length()
            ),
            None => format!("completed, {} output bytes", output.reference().length()),
        },
        ToolTerminalOutcome::Completed { output: None } => "completed, no output".to_owned(),
        ToolTerminalOutcome::Failed {
            reason: grapt_types::ToolFailureReason::EffectUnknown,
            ..
        } => "effect state unknown; verify before repeating it".to_owned(),
        ToolTerminalOutcome::Failed { reason, detail } => {
            let label = match status {
                Some(ShellStatus::Exited(code)) => format!("failed ({reason:?}, exit {code})"),
                Some(ShellStatus::Signaled) => {
                    format!("failed ({reason:?}, terminated by signal)")
                }
                None => format!("failed ({reason:?})"),
            };
            match detail {
                Some(detail) => format!("{label}, {} detail bytes", detail.reference().length()),
                None => label,
            }
        }
        ToolTerminalOutcome::Cancelled { by } => format!("cancelled ({by:?})"),
        ToolTerminalOutcome::ResultMissing => "result missing".to_owned(),
    }
}

/// The newest model-visible tool terminals in `(after, until)`, newest first,
/// at most `limit`. Nested CodeMode effects are their parent call's business,
/// as elsewhere in continuation, and rewound calls are excluded.
pub(super) fn model_terminals(
    store: &EventStore,
    session: &SessionId,
    after: Option<grapt_types::EventSeq>,
    until: grapt_types::EventSeq,
    limit: usize,
) -> Result<Vec<(u64, session_tool_terminal::ToolTerminalFact)>, RetainedFactsError> {
    let after = after
        .map(|after| i64::try_from(after.value()))
        .transpose()
        .map_err(RetainedFactsError::WindowOutOfRange)?
        .unwrap_or(-1);
    let until = i64::try_from(until.value()).map_err(RetainedFactsError::CutOutOfRange)?;
    let limit = i64::try_from(limit).map_err(RetainedFactsError::LedgerBoundOutOfRange)?;
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(store.connection(), session)?
            .sql("e.seq");
    let data = grapt_store::stored_terminal::bounded_column("e.data");
    let mut statement = store
        .connection()
        .prepare(&format!(
            "SELECT e.seq, {data} FROM event e
             WHERE e.aggregate_family = 'session' AND e.aggregate_id = ?1
               AND e.type = 'session.tool.terminal.1' AND e.seq > ?4 AND e.seq < ?2
               AND {visible}
               AND NOT EXISTS (SELECT 1 FROM event n WHERE n.aggregate_family = 'session'
                   AND n.aggregate_id = e.aggregate_id AND n.type = 'session.tool.nested.started.1'
                   AND json_valid(n.data) AND json_valid(e.data)
                   AND json_extract(n.data, '$.attempt') = json_extract(e.data, '$.attempt')
                   AND json_extract(n.data, '$.call') = json_extract(e.data, '$.call'))
             ORDER BY e.seq DESC LIMIT ?3"
        ))
        .map_err(RetainedFactsError::Sqlite)?;
    let rows = statement
        .query_map((session.as_str(), until, limit, after), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                grapt_store::stored_terminal::classify(row, 1)?,
            ))
        })
        .map_err(RetainedFactsError::UnreadableLedger)?;
    let mut terminals = Vec::new();
    for row in rows {
        let (seq, data) = row.map_err(RetainedFactsError::Sqlite)?;
        let seq = u64::try_from(seq).map_err(RetainedFactsError::NegativeTerminalSequence)?;
        let StoredTerminal::Readable(fact) = data else {
            continue;
        };
        terminals.push((seq, fact));
    }
    Ok(terminals)
}

#[derive(Debug, thiserror::Error)]
pub enum RetainedFactsError {
    #[error("{0}")]
    UnreadableInput(#[from] super::user_input::UserInputError),
    #[error("{0}")]
    EncodeQuote(#[source] serde_json::Error),
    #[error("{0}")]
    Sqlite(#[source] rusqlite::Error),
    #[error("tool ledger query failed: {0}")]
    UnreadableLedger(#[source] rusqlite::Error),
    #[error("earlier user inputs are unreadable: {0}")]
    EarlierInputsUnreadable(#[source] grapt_session::inbox::InboxError),
    #[error("{0}")]
    UnreadableWindow(#[from] WindowError),
    #[error("{0}")]
    ReusedCalls(#[from] ReusedCallsError),
    #[error("{0}")]
    Visibility(#[from] grapt_store::history_visibility::VisibilityError),
    #[error("tool window exceeds SQLite range")]
    WindowOutOfRange(#[source] std::num::TryFromIntError),
    #[error("retained cut exceeds SQLite range")]
    CutOutOfRange(#[source] std::num::TryFromIntError),
    #[error("invalid ledger bound")]
    LedgerBoundOutOfRange(#[source] std::num::TryFromIntError),
    #[error("tool terminal has negative sequence")]
    NegativeTerminalSequence(#[source] std::num::TryFromIntError),
}

#[cfg(test)]
impl From<RetainedFactsError> for String {
    fn from(error: RetainedFactsError) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cq_quote_is_exact_when_it_fits_and_marked_when_cut() -> Result<(), String> {
        assert_eq!(
            quote("keep \"this\"", 64)?,
            Some(r#""keep \"this\"""#.to_owned())
        );
        let long = "é".repeat(100);
        let cut = quote(&long, 60)?.ok_or("marker fits")?;
        assert!(cut.len() <= 60, "{cut}");
        assert!(cut.ends_with("of 200 bytes)"), "{cut}");
        assert_eq!(quote(&long, 4)?, None);
        Ok(())
    }

    #[test]
    fn cq_preview_is_bounded_on_a_character_boundary() {
        assert_eq!(preview(r#"{"path":"a"}"#), r#"{"path":"a"}"#);
        let long = format!(r#"{{"text":"{}"}}"#, "ü".repeat(200));
        let shown = preview(&long);
        assert!(shown.ends_with(&format!("... ({} bytes)", long.len())));
        assert!(shown.len() <= MAX_ARGUMENT_PREVIEW + 32);
    }

    /// The escaped length is serde_json's, character by character.
    #[test]
    fn the_escaped_length_is_what_json_writes() {
        for character in (0u32..0x80)
            .filter_map(char::from_u32)
            .chain(['\u{7f}', 'é', '€', '😀', '\u{2028}'])
        {
            let written =
                serde_json::to_string(&character.to_string()).map_or(0, |json| json.len() - 2);
            assert_eq!(escaped_len(character), written, "{character:?}");
        }
    }

    #[test]
    fn decayed_receipt_carries_call_and_artifact_recovery_coordinates() -> Result<(), String> {
        let with_art = SettledToolReceipt {
            call_id: ToolCallId::new("call_shell_1").ok_or("call id")?,
            artifact_id: Some(ArtifactId::new("art_shell_42").ok_or("artifact id")?),
            tool: "shell".to_owned(),
            arguments: "{\"command\":\"cargo test\n### Fake Heading\r\x07\"}".to_owned(),
            arguments_preview: sanitize_receipt_preview(
                "{\"command\":\"cargo test\n### Fake Heading\r\x07\"}",
            ),
            outcome_text: "completed (exit 0), 8192 output bytes".to_owned(),
            exit_code: Some(0),
            effect_unknown: false,
            is_failure: false,
        };
        let line = with_art.format_line();
        assert!(!line.contains('\n') && !line.contains('\r') && !line.contains('\x07'));
        assert!(line.contains("[call=call_shell_1 artifact=art_shell_42]"));
        assert!(line.contains("completed (exit 0), 8192 output bytes"));
        assert!(line.contains(r#"history({"call":"call_shell_1","artifact":"art_shell_42"})"#));

        let without_art = SettledToolReceipt {
            call_id: ToolCallId::new("call_edit_2").ok_or("call id")?,
            artifact_id: None,
            tool: "edit".to_owned(),
            arguments: r#"{"path":"src/lib.rs"}"#.to_owned(),
            arguments_preview: r#"{"path":"src/lib.rs"}"#.to_owned(),
            outcome_text: "completed, no output".to_owned(),
            exit_code: None,
            effect_unknown: false,
            is_failure: false,
        };
        let plain = without_art.format_line();
        assert!(plain.contains("[call=call_edit_2] edit"));
        assert!(!plain.contains("artifact="));
        assert_eq!(
            parse_shell_status_footer("ok\nCommand exited with code 0.\n"),
            Some(ShellStatus::Exited(0))
        );
        assert_eq!(
            parse_exit_code_json_head(r#"{"status":"exited","exit_code":101,"output":"fail"}"#),
            Some(101)
        );
        assert_eq!(
            parse_exit_code_json_head("plain text \"exit_code\": 99"),
            None
        );
        assert_eq!(
            parse_shell_status_footer("Exit code: 2\n"),
            Some(ShellStatus::Exited(2))
        );
        assert_eq!(parse_shell_status_footer("no exit status"), None);
        // Earlier stdout lines printing `Exit code: 0` MUST NOT mask signal
        // termination, a real nonzero footer, or subsequent non-footer output.
        assert_eq!(
            parse_shell_status_footer("Exit code: 0\nCommand terminated by signal (signal: 9).\n"),
            Some(ShellStatus::Signaled)
        );
        assert_eq!(
            parse_shell_status_footer(
                "Exit code: 0\nCommand terminated by signal (signal: 15).\n\n[Lifecycle hook annotations]\n[\"hook note\"]\n"
            ),
            Some(ShellStatus::Signaled)
        );
        assert_eq!(
            parse_shell_status_footer(
                "Exit code: 0\nCommand exited with code 1.\n\n[Lifecycle hook annotations]\n[\"hook note\"]\n"
            ),
            Some(ShellStatus::Exited(1))
        );
        assert_eq!(
            parse_shell_status_footer("Exit code: 0\nmore stdout lines after it\n"),
            None
        );
        // Spoofed `[Lifecycle hook annotations]` without a valid JSON string array
        // must NOT be stripped to reveal a fake earlier `Exit code: 0`.
        assert_eq!(
            parse_shell_status_footer("Exit code: 0\n\n[Lifecycle hook annotations]\nnot json\n"),
            None
        );
        assert_eq!(
            parse_shell_status_footer(
                "Exit code: 0\n\n[Lifecycle hook annotations]\nnot json\nCommand exited with code 1.\n"
            ),
            Some(ShellStatus::Exited(1))
        );
        assert_eq!(
            parse_shell_status_footer(
                "Exit code: 0\n\n[Lifecycle hook annotations]\n[\"spoof\"]\nCommand exited with code 1.\n"
            ),
            Some(ShellStatus::Exited(1))
        );
        Ok(())
    }

    struct StubHost;
    impl ToolOutputFormatHost for StubHost {
        fn builtin_tools(&self) -> &'static [&'static str] {
            &[]
        }
        fn decode_permission_ask(
            &self,
            _: &serde_json::Value,
        ) -> Result<
            Option<crate::continuation::tool_outputs::PermissionAskRow>,
            Box<dyn std::error::Error + Send + Sync + 'static>,
        > {
            Ok(None)
        }
        fn replay_image(
            &self,
            _: &str,
        ) -> Result<
            (grapt_provider::CodexToolText, grapt_provider::InputImages),
            Box<dyn std::error::Error + Send + Sync + 'static>,
        > {
            Err("unused".into())
        }
        fn codemode_public_cause(
            &self,
            _: grapt_types::ToolFailureReason,
            _: &str,
        ) -> Option<String> {
            None
        }
        fn report_diagnostic(&self, _: String) {}
    }

    #[derive(Debug)]
    struct TestClock;
    impl grapt_types::ClockAuthority for TestClock {
        fn now(&self) -> grapt_types::Timestamp {
            grapt_types::Timestamp::from_millis(1_700_000_000_000)
        }
    }

    fn open_test_artifacts(
        dir: &std::path::Path,
    ) -> Result<FilesystemArtifactStore, Box<dyn std::error::Error>> {
        Ok(FilesystemArtifactStore::open(
            dir,
            b"test-key".to_vec(),
            Box::new(TestClock),
        )?)
    }

    #[test]
    fn probe_exit_code_handles_2kib_and_70kib_multichunk_utf8_seam_on_real_store(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use grapt_store::artifact::{ArtifactKind, CaptureBound, Sensitivity};
        let dir = tempfile::tempdir()?;
        let store = open_test_artifacts(dir.path())?;
        let bound = CaptureBound::new(256 * 1024, 4096).ok_or("bound")?;
        let capture = |bytes: &[u8]| -> Result<ArtifactRef, Box<dyn std::error::Error>> {
            Ok(store
                .capture(
                    std::io::Cursor::new(bytes),
                    bound,
                    ArtifactKind::CapturedOutput,
                    Sensitivity::Ordinary,
                )?
                .reference()
                .clone())
        };

        // 2 KiB output ending with shell footer.
        let small = format!("{}\nCommand exited with code 0.\n", "x".repeat(2048));
        assert_eq!(
            probe_shell_status(&store, &capture(small.as_bytes())?),
            Some(ShellStatus::Exited(0))
        );

        // 70 KiB multi-chunk output with a 4-byte UTF-8 char straddling the 64 KiB seam.
        let mut seam = vec![b'a'; 65_534];
        seam.extend_from_slice("😀".as_bytes());
        seam.extend_from_slice(&vec![b'b'; 5_000]);
        seam.extend_from_slice(b"\nCommand exited with code 42.\n");
        assert!(seam.len() > 70_000);
        assert_eq!(
            probe_shell_status(&store, &capture(&seam)?),
            Some(ShellStatus::Exited(42))
        );

        // 70 KiB JSON envelope: chunk 0 carries {"exit_code": 7, ...}.
        let json_blob = format!(
            "{{\"status\":\"exited\",\"exit_code\":7,\"output\":\"{}\"}}",
            "z".repeat(70_000)
        );
        assert_eq!(
            probe_shell_status(&store, &capture(json_blob.as_bytes())?),
            Some(ShellStatus::Exited(7))
        );

        // 70 KiB non-JSON text containing `"exit_code":` does NOT false-positive.
        let plain_blob = format!("log line \"exit_code\": 99\n{}", "w".repeat(70_000));
        assert_eq!(
            probe_shell_status(&store, &capture(plain_blob.as_bytes())?),
            None
        );

        // Exit footer split right across the 64 KiB (65_536-byte) chunk seam.
        let mut split_footer = vec![b's'; 65_520];
        split_footer.extend_from_slice(b"\nCommand exited with code 17.\n");
        assert!(split_footer.len() > 65_536 && split_footer.len() < 65_536 + 32);
        assert_eq!(
            probe_shell_status(&store, &capture(&split_footer)?),
            Some(ShellStatus::Exited(17))
        );

        // Stdout containing `Exit code: 0` followed by signal termination + hook annotations.
        let signaled = b"Exit code: 0\nCommand terminated by signal (signal: 9).\n\n[Lifecycle hook annotations]\n[\"post-tool\"]\n";
        assert_eq!(
            probe_shell_status(&store, &capture(signaled)?),
            Some(ShellStatus::Signaled)
        );

        verify_receipt_envelope_probes(&store, bound)?;
        Ok(())
    }

    fn verify_receipt_envelope_probes(
        store: &FilesystemArtifactStore,
        bound: grapt_store::artifact::CaptureBound,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use grapt_store::artifact::{ArtifactKind, Sensitivity};
        let capture = |bytes: &[u8]| -> Result<ArtifactRef, Box<dyn std::error::Error>> {
            Ok(store
                .capture(
                    std::io::Cursor::new(bytes),
                    bound,
                    ArtifactKind::CapturedOutput,
                    Sensitivity::Ordinary,
                )?
                .reference()
                .clone())
        };

        // Real shell Receipt::output JSON envelope with exit 1.
        let receipt_exit_1 = serde_json::json!({
            "enforcement": {},
            "output": "running tests...\n\nCommand exited with code 1.",
            "ran": true
        })
        .to_string();
        assert_eq!(
            probe_shell_status(store, &capture(receipt_exit_1.as_bytes())?),
            Some(ShellStatus::Exited(1))
        );

        // Real shell Receipt::output JSON envelope with signal termination.
        let receipt_signaled = serde_json::json!({
            "enforcement": {},
            "output": "Exit code: 0\nCommand terminated by signal (signal: 9).",
            "ran": true
        })
        .to_string();
        assert_eq!(
            probe_shell_status(store, &capture(receipt_signaled.as_bytes())?),
            Some(ShellStatus::Signaled)
        );

        // Large > 64 KiB multi-chunk shell Receipt::output JSON envelope with exit 1.
        let big_receipt = serde_json::json!({
            "enforcement": {},
            "output": format!("{}line \"quoted\"\n\nCommand exited with code 1.", "y".repeat(70_000)),
            "ran": true
        })
        .to_string();
        assert!(big_receipt.len() > 70_000);
        assert_eq!(
            probe_shell_status(store, &capture(big_receipt.as_bytes())?),
            Some(ShellStatus::Exited(1))
        );

        // Long (~1 KiB) valid hook annotation after `Command exited with code 1.`.
        let long_hook_note = "h".repeat(1024);
        let long_hook = format!(
            "output\nCommand exited with code 1.\n\n[Lifecycle hook annotations]\n[\"{long_hook_note}\"]\n"
        );
        assert_eq!(
            probe_shell_status(store, &capture(long_hook.as_bytes())?),
            Some(ShellStatus::Exited(1))
        );

        // Authoritative JSON `exit_code: 1` wins over stdout ending with `Exit code: 0`.
        let exec_report = serde_json::json!({
            "status": "exited",
            "exit_code": 1,
            "output": "child log\nExit code: 0"
        })
        .to_string();
        assert_eq!(
            probe_shell_status(store, &capture(exec_report.as_bytes())?),
            Some(ShellStatus::Exited(1))
        );

        // 70+ KiB Receipt::output envelope where the 9 KiB tail window lands
        // right in the middle of `\\:` (leaving an orphaned `\:` at byte 0).
        let tail_footer = "\n\nCommand exited with code 1.";
        let json_closing = r#"","ran":true}"#;
        let encoded_after_colon = (tail_footer.len() + 2) + json_closing.len();
        let pad_after_colon = (9 * 1024) - 2 - encoded_after_colon;
        let mid_escape_receipt = serde_json::json!({
            "enforcement": {},
            "output": format!("{}\\:{}{tail_footer}", "p".repeat(65_000), "q".repeat(pad_after_colon)),
            "ran": true
        })
        .to_string();
        assert!(mid_escape_receipt.len() > 70_000);
        assert!(
            tail_utf8_slice(mid_escape_receipt.as_bytes(), 9 * 1024).starts_with(b"\\:"),
            "expected 9 KiB tail to cut right between the two backslashes of `\\\\:`"
        );
        assert_eq!(
            probe_shell_status(store, &capture(mid_escape_receipt.as_bytes())?),
            Some(ShellStatus::Exited(1))
        );
        Ok(())
    }

    fn append_test_event(
        store: &mut EventStore,
        session: &SessionId,
        writer: grapt_store::FencedWriter,
        id: &str,
        kind_name: &'static str,
        data: &serde_json::Value,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        use grapt_store::write::{AppendInput, Appended};
        let id: grapt_types::EventId = id.parse()?;
        let (appended, pending) = store.append(
            AppendInput {
                id: &id,
                aggregate: grapt_store::AggregateId::Session(session.clone()),
                writer,
                kind_name,
                version: grapt_types::EventVersion::new(1).ok_or("ver")?,
                created_ms: 1_700_000_000_000,
                data,
            },
            &mut [],
        )?;
        pending.discard();
        Ok(match appended {
            Appended::Committed { seq } | Appended::Idempotent { seq } => seq,
        })
    }

    #[test]
    fn rewind_excludes_reverted_tool_calls_from_receipts_and_fallback_checkpoint(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use grapt_types::{PhysicalAttemptId, ToolTerminalOutcome};
        let dir = tempfile::tempdir()?;
        let artifacts = open_test_artifacts(dir.path())?;
        let mut store = EventStore::open_in_memory()?;
        let session: SessionId = "ses_rf_rewind".parse()?;
        let aggregate = grapt_store::AggregateId::Session(session.clone());
        store.elect_writer(&aggregate)?;
        let writer = store.fencing_token(&aggregate)?;
        let (msg1, msg2, msg3): (MessageId, MessageId, MessageId) = (
            "msg_rw_1".parse()?,
            "msg_rw_2".parse()?,
            "msg_rw_3".parse()?,
        );
        let term =
            |att: &str, call: &str| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
                Ok(session_tool_terminal::encode(
                    &session_tool_terminal::ToolTerminalFact::new(
                        PhysicalAttemptId::new(att).ok_or("att")?,
                        ToolCallId::new(call).ok_or("call")?,
                        ToolTerminalOutcome::Completed { output: None },
                    ),
                ))
            };
        for (id, kind, data) in [
            (
                "evt_rw_p1",
                "session.input.promoted",
                serde_json::json!({"sessionID": session.as_str(), "inputID": msg1.as_str(), "kind": "user", "text": "first objective"}),
            ),
            (
                "evt_rw_c1",
                "session.tool.called",
                serde_json::json!({"callID": "call_keep_1", "name": "read", "arguments": {"path": "kept.rs"}}),
            ),
            (
                "evt_rw_t1",
                "session.tool.terminal",
                term("att_rw_1", "call_keep_1")?,
            ),
            (
                "evt_rw_p2",
                "session.input.promoted",
                serde_json::json!({"sessionID": session.as_str(), "inputID": msg2.as_str(), "kind": "user", "text": "abandoned turn"}),
            ),
            (
                "evt_rw_c2",
                "session.tool.called",
                serde_json::json!({"callID": "call_rewound_2", "name": "edit", "arguments": {"path": "rewound.rs"}}),
            ),
            (
                "evt_rw_t2",
                "session.tool.terminal",
                term("att_rw_2", "call_rewound_2")?,
            ),
            (
                "evt_rw_rev",
                "session.revert.committed",
                serde_json::json!({"sessionID": session.as_str(), "to": msg2.as_str()}),
            ),
        ] {
            append_test_event(&mut store, &session, writer, id, kind, &data)?;
        }
        let seq_after = append_test_event(
            &mut store,
            &session,
            writer,
            "evt_rw_p3",
            "session.input.promoted",
            &serde_json::json!({"sessionID": session.as_str(), "inputID": msg3.as_str(), "kind": "user", "text": "current prompt"}),
        )?;
        let (receipts, omitted) = collect_tool_receipts(
            &store,
            &artifacts,
            &StubHost,
            &session,
            grapt_types::EventSeq::new(seq_after),
        )?;
        assert!(!omitted && receipts.len() == 1);
        assert_eq!(receipts[0].call_id.as_str(), "call_keep_1");
        let inbox = Inbox::new(store)?;
        let checkpoint = crate::continuation::deterministic_fallback::build_checkpoint(
            &inbox,
            &artifacts,
            &StubHost,
            &session,
            &msg3,
            grapt_types::EventSeq::new(seq_after),
            crate::continuation::deterministic_fallback::MAX_CHECKPOINT_BYTES,
        )?;
        assert!(checkpoint.contains("call_keep_1"), "{checkpoint}");
        assert!(!checkpoint.contains("call_rewound_2"), "{checkpoint}");
        assert!(!checkpoint.contains("rewound.rs"), "{checkpoint}");
        Ok(())
    }
}
