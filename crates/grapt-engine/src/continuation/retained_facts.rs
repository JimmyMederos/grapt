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
const EXIT_CODE_PROBE_BYTES: u64 = 512;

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
    tool_ledger(inbox.store(), artifacts, host, session, until, &mut facts)?;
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
    pub is_failure: bool,
}

impl SettledToolReceipt {
    /// Render one compact, deterministic markdown bullet carrying `call_id`,
    /// `artifact_id` (when present), tool name, concise target/outcome, and
    /// exact on-demand `history(...)` recovery arguments.
    pub fn format_line(&self) -> String {
        let preview = if self.arguments_preview.is_empty() {
            String::new()
        } else {
            format!(" {}", self.arguments_preview)
        };
        let call = self.call_id.as_str();
        match &self.artifact_id {
            Some(artifact) => {
                let art = artifact.as_str();
                let call_json = serde_json::json!(call);
                let art_json = serde_json::json!(art);
                format!(
                    "- [call={call} artifact={art}] {}{preview} -> {} — recover with history({{\"call\":{call_json},\"artifact\":{art_json}}})",
                    self.tool, self.outcome_text
                )
            }
            None => format!(
                "- [call={call}] {}{preview} -> {}",
                self.tool, self.outcome_text
            ),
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
        let arguments_preview = preview(&arguments);
        let artifact_ref = terminal_artifact_ref(fact.outcome());
        let exit_code = artifact_ref
            .filter(|_| is_shell_tool(&tool))
            .and_then(|reference| probe_exit_code(artifacts, reference));
        let outcome_text = outcome(fact.outcome(), exit_code);
        let is_failure = !matches!(fact.outcome(), ToolTerminalOutcome::Completed { .. });
        receipts.push(SettledToolReceipt {
            call_id,
            artifact_id: artifact_ref.map(|reference| reference.id().clone()),
            tool,
            arguments,
            arguments_preview,
            outcome_text,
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
    until: grapt_types::EventSeq,
    facts: &mut String,
) -> Result<(), RetainedFactsError> {
    let (receipts, omitted) = collect_tool_receipts(store, artifacts, host, session, until)?;
    if receipts.is_empty() {
        return Ok(());
    }
    let _ = writeln!(
        facts,
        "Settled tool calls ({}newest {}, oldest first):",
        if omitted {
            "earlier calls omitted; "
        } else {
            ""
        },
        receipts.len()
    );
    for receipt in &receipts {
        let _ = writeln!(facts, "{}", receipt.format_line());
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

fn terminal_artifact_ref(outcome: &ToolTerminalOutcome) -> Option<&ArtifactRef> {
    match outcome {
        ToolTerminalOutcome::Completed { output } => output.as_ref().map(|a| a.reference()),
        ToolTerminalOutcome::Failed { detail, .. } => detail.as_ref().map(|a| a.reference()),
        ToolTerminalOutcome::Cancelled { .. } | ToolTerminalOutcome::ResultMissing => None,
    }
}

/// Bounded O(1) read of a shell output artifact's tail (or small JSON envelope)
/// to surface exit status in decayed receipts without reading large blobs.
fn probe_exit_code(artifacts: &FilesystemArtifactStore, reference: &ArtifactRef) -> Option<i64> {
    let len = reference.length();
    if len == 0 {
        return None;
    }
    let budget = ReadBudget::new(EXIT_CODE_PROBE_BYTES)?;
    let offset = len.saturating_sub(EXIT_CODE_PROBE_BYTES);
    let tail_page = artifacts.fetch(reference, offset, budget).ok()?;
    let tail_text = std::str::from_utf8(tail_page.bytes()).ok()?;
    if let Some(code) = parse_exit_code_from_snippet(tail_text) {
        return Some(code);
    }
    if offset > 0 {
        let head_page = artifacts.fetch(reference, 0, budget).ok()?;
        let head_text = std::str::from_utf8(head_page.bytes()).ok()?;
        return parse_exit_code_from_snippet(head_text);
    }
    None
}

fn parse_exit_code_from_snippet(text: &str) -> Option<i64> {
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Command exited with code ") {
            if let Some(code) = rest.strip_suffix('.').and_then(|s| s.parse::<i64>().ok()) {
                return Some(code);
            }
        }
        if let Some(rest) = trimmed.strip_prefix("Exit code: ") {
            if let Ok(code) = rest.trim().parse::<i64>() {
                return Some(code);
            }
        }
    }
    let marker = "\"exit_code\":";
    let start = text.find(marker)? + marker.len();
    let rest = text[start..].trim_start();
    let digits_len = rest
        .bytes()
        .enumerate()
        .take_while(|(i, b)| (*i == 0 && *b == b'-') || b.is_ascii_digit())
        .count();
    (digits_len > 0)
        .then(|| rest[..digits_len].parse::<i64>().ok())
        .flatten()
}

fn outcome(outcome: &ToolTerminalOutcome, exit_code: Option<i64>) -> String {
    match outcome {
        ToolTerminalOutcome::Completed {
            output: Some(output),
        } => match exit_code {
            Some(code) => format!(
                "completed (exit {code}), {} output bytes",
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
            let status = match exit_code {
                Some(code) => format!("failed ({reason:?}, exit {code})"),
                None => format!("failed ({reason:?})"),
            };
            match detail {
                Some(detail) => format!("{status}, {} detail bytes", detail.reference().length()),
                None => status,
            }
        }
        ToolTerminalOutcome::Cancelled { by } => format!("cancelled ({by:?})"),
        ToolTerminalOutcome::ResultMissing => "result missing".to_owned(),
    }
}

/// The newest model-visible tool terminals in `(after, until)`, newest first,
/// at most `limit`. Nested CodeMode effects are their parent call's business,
/// as elsewhere in continuation.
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
    let data = grapt_store::stored_terminal::bounded_column("e.data");
    let mut statement = store
        .connection()
        .prepare(&format!(
            "SELECT e.seq, {data} FROM event e
             WHERE e.aggregate_family = 'session' AND e.aggregate_id = ?1
               AND e.type = 'session.tool.terminal.1' AND e.seq > ?4 AND e.seq < ?2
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
            arguments: r#"{"command":"cargo test"}"#.to_owned(),
            arguments_preview: r#"{"command":"cargo test"}"#.to_owned(),
            outcome_text: "completed (exit 0), 8192 output bytes".to_owned(),
            is_failure: false,
        };
        let line = with_art.format_line();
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
            is_failure: false,
        };
        let plain = without_art.format_line();
        assert!(plain.contains("[call=call_edit_2] edit"));
        assert!(!plain.contains("artifact="));
        assert_eq!(
            parse_exit_code_from_snippet("ok\nCommand exited with code 0.\n"),
            Some(0)
        );
        assert_eq!(
            parse_exit_code_from_snippet(r#"{"status":"exited","exit_code":101,"output":"fail"}"#),
            Some(101)
        );
        assert_eq!(parse_exit_code_from_snippet("Exit code: 2\n"), Some(2));
        assert_eq!(parse_exit_code_from_snippet("no exit status"), None);
        Ok(())
    }
}
