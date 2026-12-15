//! Public advisory notice projection and bounded skipped-kind reporting.
use grapt_types::{ExecutionId, MessageId, SessionId};
use serde_json::json;

/// The system notice a context-trimmed request leaves in its history.
pub(crate) const CONTEXT_TRIM_LABEL: &str = "Context trimmed: older complete exchanges were omitted from this request because automatic compaction could not reduce the context enough. Current instructions, authorization and the latest user prompt are retained; your durable history is intact.";

mod interrupted_turn;
mod provider_error_detail {
    //! Provider-error-detail notices as system rows.
    use super::{message_id, system_row, HistoryNoticeError, NoticeRows};

    /// Append every notice as its system row, oldest first.
    pub(super) fn append(
        rows: &mut impl NoticeRows,
        notices: Vec<grapt_session::notice::ProviderErrorDetailNotice>,
    ) -> Result<(), HistoryNoticeError> {
        for notice in notices {
            let (seq, id, raw) = row(notice)?;
            rows.push_rendered(seq, id, raw);
        }
        Ok(())
    }

    fn row(
        notice: grapt_session::notice::ProviderErrorDetailNotice,
    ) -> Result<(u64, String, String), HistoryNoticeError> {
        let id = message_id(&notice.position, HistoryNoticeError::MissingEventPrefix)?;
        let raw = system_row(serde_json::json!({
            "type":"system", "id":id,
            "metadata":{"providerErrorDetail":true,"executionID":notice.execution.as_str(),"attemptID":notice.attempt.as_str()},
            "time":{"created":notice.position.created_ms}, "text":notice.outcome.text(),
        }))?;
        Ok((notice.position.seq, id, raw))
    }
}

pub(super) trait NoticeRows {
    fn push_rendered(&mut self, seq: u64, id: String, raw: String);
}

#[derive(Debug, thiserror::Error)]
pub(super) enum HistoryNoticeError {
    #[error("{0}")]
    Decode(#[source] serde_json::Error),
    #[error("{0}")]
    Encode(#[source] serde_json::Error),
    #[error("notice event identity has no prefix")]
    MissingEventPrefix,
    #[error("sandbox notice event identity has no prefix")]
    MissingSandboxPrefix,
    #[error("tool exclusion event identity has no prefix")]
    MissingToolExclusionPrefix,
    #[error("interrupted-turn notice event identity has no prefix")]
    MissingInterruptedTurnPrefix,
    #[error("context trim event has no prefix")]
    MissingContextTrimPrefix,
    #[error("hook notice id has no prefix")]
    MissingLifecycleHookPrefix,
}

fn system_row(value: serde_json::Value) -> Result<String, HistoryNoticeError> {
    let message: grapt_api::wire::SessionMessageSystemDto =
        serde_json::from_value(value).map_err(HistoryNoticeError::Decode)?;
    serde_json::to_string(&message).map_err(HistoryNoticeError::Encode)
}

/// A Session and the exact skipped kind names, as a structured key: no
/// delimiter can make two different kind sets look alike.
type SkippedKey = (String, Vec<String>);

/// The (Session, skipped kinds) pairs this process has already reported.
static SKIPPED_NOTICES_SEEN: std::sync::Mutex<std::collections::BTreeSet<SkippedKey>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());
/// Past this many reported pairs the set starts over: bounded memory, at
/// worst one repeated line per pair.
const MAX_SKIPPED_NOTICES_SEEN: usize = 1024;

/// A Session and one gap's exact durable coordinate, kind and class, as a
/// structured key: no delimiter can make two different gaps look alike.
type OmittedKey = (String, u64, String, &'static str);

/// The individual gaps this process has already logged.
static OMITTED_ROWS_SEEN: std::sync::Mutex<std::collections::BTreeSet<OmittedKey>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Log each unreadable owned item ONCE, at its own durable coordinate.
///
/// Per item, not per page: a page whose set changes because one new bad row
/// appeared must still announce that row, and a page that reports the same gap
/// again must not repeat it. The line carries the sequence, the kind and the
/// class, which is what a writer needs to find the producer; the decoder's own
/// text rides along as the detail and never reaches a user-facing surface.
pub(crate) fn log_omissions(
    session: &SessionId,
    omissions: &[grapt_session::HistoryOmission],
) -> usize {
    if omissions.is_empty() {
        return 0;
    }
    let mut seen = OMITTED_ROWS_SEEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut logged = 0usize;
    for omission in omissions {
        if seen.len() >= MAX_SKIPPED_NOTICES_SEEN {
            seen.clear();
        }
        let key = (
            session.as_str().to_owned(),
            omission.seq,
            omission.kind.clone(),
            omission.class.name(),
        );
        if !seen.insert(key) {
            continue;
        }
        logged = logged.saturating_add(1);
        grapt_extensions::server_log::warn(format_args!(
            "session {session}: omitted unreadable history at seq {} kind {:?} class {}: {}",
            omission.seq,
            omission.kind,
            omission.class.name(),
            omission.detail
        ));
    }
    logged
}

/// The diagnostic line for notices a read skipped, the first time this
/// process sees that Session with those kinds; None otherwise. Counts are
/// left out of the key, so a growing count is not re-announced. Each name
/// is shown escaped and quoted, so the line is always one printable line.
fn skipped_notice_line(
    session: &SessionId,
    skipped: &[grapt_session::notice::SkippedKind],
    seen: &mut std::collections::BTreeSet<SkippedKey>,
) -> Option<String> {
    if skipped.is_empty() {
        return None;
    }
    let key = (
        session.as_str().to_owned(),
        skipped.iter().map(|skip| skip.kind.clone()).collect(),
    );
    if seen.len() >= MAX_SKIPPED_NOTICES_SEEN {
        seen.clear();
    }
    if !seen.insert(key) {
        return None;
    }
    let kinds = skipped
        .iter()
        .map(|skip| format!("{:?} x{}", skip.kind, skip.count))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "session {session}: skipped notices of unknown kinds: {kinds}"
    ))
}

/// A prompt that was admitted but not run yet, as a system row: the user's
/// to read, never the provider's.
fn not_run_yet_message(
    id: &str,
    created: i64,
    queued: &MessageId,
    reason: &str,
) -> Result<String, HistoryNoticeError> {
    // messageID names the queued prompt, which history shows only once it
    // runs: a client that admitted it finds this notice by it.
    system_row(json!({
        "type": "system",
        "id": id,
        "metadata": {"notRunYet": true, "messageID": queued.as_str()},
        "time": {"created": created},
        "text": not_run_yet_text(reason),
    }))
}

/// What the user is told when an execution stopped because the model kept
/// repeating what its context already summarized.
pub(super) const CONTEXT_REPEATED_TEXT: &str = "The model kept re-reading content it had already summarized, and its context is now full, so the execution stopped. Its work so far is kept in the Session. Start a new session, or narrow the task so it needs less of what was read.";

/// The context-repeated notice as a system row beside its execution's
/// failure: the user's to read, never the provider's.
fn context_repeated_message(
    id: &str,
    created: i64,
    execution: &ExecutionId,
) -> Result<String, HistoryNoticeError> {
    system_row(json!({
        "type": "system",
        "id": id,
        "metadata": {"contextRepeated": true, "executionID": execution.as_str()},
        "time": {"created": created},
        "text": CONTEXT_REPEATED_TEXT,
    }))
}

/// Why an execution stopped on an unusable summary, and what to do next.
/// True whether the retry also failed or could not be
/// admitted (review CF-H1).
pub(super) const COMPACTION_FAILED_TEXT: &str = "Couldn't summarize the conversation to free up context (the model's summary was unusable). Your history is intact. Try again, or start a new session from here.";

/// An execution that stopped on an unusable summary, as a system row.
fn compaction_failed_message(
    id: &str,
    created: i64,
    execution: &ExecutionId,
) -> Result<String, HistoryNoticeError> {
    system_row(json!({
        "type": "system",
        "id": id,
        "metadata": {"compactionFailed": true, "executionID": execution.as_str()},
        "time": {"created": created},
        "text": COMPACTION_FAILED_TEXT,
    }))
}

/// A config key the Session's configuration sets that Grapt accepts but does
/// not apply, as a system row: named once per Session per key.
fn config_ignored_message(
    id: &str,
    created: i64,
    key: &str,
    reason: &str,
) -> Result<String, HistoryNoticeError> {
    system_row(json!({
        "type": "system",
        "id": id,
        "metadata": {"configIgnored": true, "key": key},
        "time": {"created": created},
        "text": config_ignored_text(key, reason),
    }))
}

/// The config-ignored notice's words.
pub(super) fn config_ignored_text(key: &str, reason: &str) -> String {
    format!("Config key {key} is accepted but not applied; {reason}.")
}

/// The not-run-yet notice's words.
pub(super) fn not_run_yet_text(reason: &str) -> String {
    format!(
        "Not run yet: {reason}. Your message is queued and runs on the next turn once this is fixed."
    )
}

/// A durable MCP notice as a system row. It is the user's to read only: the
/// provider's history is folded from the event log, not from these rows.
fn notice_message(
    id: &str,
    created: i64,
    unavailable: &[grapt_session::notice::Unavailable],
) -> Result<String, HistoryNoticeError> {
    let text = if unavailable.is_empty() {
        "MCP servers are available again.".to_owned()
    } else {
        let sources = unavailable
            .iter()
            .map(|entry| format!("{} ({})", entry.source, entry.reason))
            .collect::<Vec<_>>()
            .join("; ");
        format!("MCP unavailable this turn: {sources}")
    };
    system_row(json!({
        "type": "system",
        "id": id,
        "metadata": {"mcpUnavailable": true},
        "time": {"created": created},
        "text": text,
    }))
}

fn append_execution_notices(
    trimmed: Vec<grapt_session::notice::ContextTrimNotice>,
    failed: Vec<grapt_session::notice::StepFailureNotice>,
    rows: &mut impl NoticeRows,
) -> Result<(), HistoryNoticeError> {
    for notice in trimmed {
        let (seq, id, raw) = context_trim_row(notice)?;
        rows.push_rendered(seq, id, raw);
    }
    for notice in failed {
        let (seq, id, raw) = step_failure_row(notice)?;
        rows.push_rendered(seq, id, raw);
    }
    Ok(())
}

fn context_trim_row(
    notice: grapt_session::notice::ContextTrimNotice,
) -> Result<(u64, String, String), HistoryNoticeError> {
    let id = message_id(
        &notice.position,
        HistoryNoticeError::MissingContextTrimPrefix,
    )?;
    let raw = system_row(json!({
        "type":"system", "id":id, "time":{"created":notice.position.created_ms}, "text":CONTEXT_TRIM_LABEL,
        "metadata":{"contextTrimmed":true,"executionID":notice.execution.as_str(),"contextEstimate":notice.estimate.metadata(),
            "omittedBeforeSeq":notice.window_floor.map(grapt_types::EventSeq::value)}
    }))?;
    Ok((notice.position.seq, id, raw))
}

fn lifecycle_hook_row(
    notice: grapt_session::notice::LifecycleHookNotice,
) -> Result<(u64, String, String), HistoryNoticeError> {
    use grapt_session::notice::LifecycleHookScope;
    let id = message_id(
        &notice.position,
        HistoryNoticeError::MissingLifecycleHookPrefix,
    )?;
    let mut metadata = serde_json::json!({"lifecycleHook":true,"event":notice.event.as_str()});
    match &notice.scope {
        LifecycleHookScope::Session => metadata["sessionOnly"] = true.into(),
        LifecycleHookScope::Execution(id) => metadata["executionID"] = id.as_str().into(),
        LifecycleHookScope::Input(id) => metadata["messageID"] = id.as_str().into(),
    }
    let raw = system_row(json!({
        "type":"system", "id":id, "time":{"created":notice.position.created_ms},
        "metadata": metadata,
        "text":format!("{} hook: {}", notice.event.as_str(), notice.text),
    }))?;
    Ok((notice.position.seq, id, raw))
}

fn step_failure_row(
    notice: grapt_session::notice::StepFailureNotice,
) -> Result<(u64, String, String), HistoryNoticeError> {
    let id = message_id(&notice.position, HistoryNoticeError::MissingEventPrefix)?;
    let raw = system_row(json!({
        "type":"system","id":id,
        "metadata":{"stepFailureDetail":true,"executionID":notice.execution.as_str(),"step":notice.step.value()},
        "time":{"created":notice.position.created_ms},"text":notice.text()
    }))?;
    Ok((notice.position.seq, id, raw))
}

/// The history message id a notice row takes from its committed event.
fn message_id(
    position: &grapt_session::CommittedPosition,
    refusal: HistoryNoticeError,
) -> Result<String, HistoryNoticeError> {
    let suffix = position
        .event
        .as_str()
        .strip_prefix("evt_")
        .ok_or(refusal)?;
    Ok(format!("msg_{suffix}"))
}

fn sandbox_worktree_config_row(
    notice: grapt_session::notice::SandboxWorktreeConfigNotice,
) -> Result<(u64, String, String), HistoryNoticeError> {
    let id = message_id(&notice.position, HistoryNoticeError::MissingSandboxPrefix)?;
    let raw = system_row(json!({
        "type": "system", "id": id,
        "metadata": {"sandboxWorktreeConfig": true},
        "time": {"created": notice.position.created_ms},
        "text": notice.text,
    }))?;
    Ok((notice.position.seq, id, raw))
}

fn tool_excluded_row(
    notice: &grapt_session::notice::ToolExcludedNotice,
) -> Result<(u64, String, String), HistoryNoticeError> {
    let id = message_id(
        &notice.position,
        HistoryNoticeError::MissingToolExclusionPrefix,
    )?;
    let raw = system_row(json!({
        "type": "system", "id": id,
        "metadata": {"toolExcluded": true},
        "time": {"created": notice.position.created_ms},
        "text": tool_excluded_text(notice).trim_end(),
    }))?;
    Ok((notice.position.seq, id, raw))
}

/// One line per excluded definition, then a bounded summary: a reader must be
/// able to see which tools are missing and why. An emptied set is the repair
/// the reader was promised when the exclusion was first announced, so it
/// renders as a real row rather than as blank text.
fn tool_excluded_text(notice: &grapt_session::notice::ToolExcludedNotice) -> String {
    let mut text = if notice.excluded.is_empty() && notice.omitted == 0 {
        "Every tool definition is offered again.".to_owned()
    } else {
        String::new()
    };
    for excluded in &notice.excluded {
        text.push_str(&format!(
            "Tool {} is not offered this Session: {}.\n",
            excluded.name, excluded.reason
        ));
    }
    if notice.omitted > 0 {
        text.push_str(&format!(
            "and {} more tool definitions are not offered this Session.\n",
            notice.omitted
        ));
    }
    text
}

/// Append the existing notice rows while the caller retains its Inbox guard.
pub(super) fn append(
    session: &SessionId,
    notices: grapt_session::notice::NoticeRead,
    rows: &mut impl NoticeRows,
) -> Result<(), HistoryNoticeError> {
    let grapt_session::notice::NoticeRead {
        mcp: notices,
        not_run_yet,
        context_repeated,
        config_ignored,
        compaction_failed,
        context_trimmed,
        provider_error_detail,
        step_failure,
        lifecycle_hook,
        sandbox_worktree_config,
        interrupted_turn,
        tool_excluded,
        skipped,
    } = notices;
    append_execution_notices(context_trimmed, step_failure, rows)?;
    for notice in sandbox_worktree_config {
        let (seq, id, raw) = sandbox_worktree_config_row(notice)?;
        rows.push_rendered(seq, id, raw);
    }
    for notice in lifecycle_hook {
        let (seq, id, raw) = lifecycle_hook_row(notice)?;
        rows.push_rendered(seq, id, raw);
    }
    provider_error_detail::append(rows, provider_error_detail)?;
    // A later build's notice kind is skipped, never silently: one
    // bounded diagnostic line, once per process, Session and kinds.
    let line = {
        let mut seen = match SKIPPED_NOTICES_SEEN.lock() {
            Ok(held) => held,
            Err(poisoned) => poisoned.into_inner(),
        };
        skipped_notice_line(session, &skipped, &mut seen)
    };
    if let Some(line) = line {
        crate::diagnostics::report(line);
    }
    interrupted_turn::append(rows, interrupted_turn)?;
    for notice in tool_excluded {
        let (seq, id, raw) = tool_excluded_row(&notice)?;
        rows.push_rendered(seq, id, raw);
    }
    for notice in not_run_yet {
        let id = message_id(&notice.position, HistoryNoticeError::MissingEventPrefix)?;
        let raw = not_run_yet_message(
            &id,
            notice.position.created_ms,
            &notice.message,
            &notice.reason,
        )?;
        rows.push_rendered(notice.position.seq, id, raw);
    }
    for notice in context_repeated {
        let id = message_id(&notice.position, HistoryNoticeError::MissingEventPrefix)?;
        let raw = context_repeated_message(&id, notice.position.created_ms, &notice.execution)?;
        rows.push_rendered(notice.position.seq, id, raw);
    }
    for notice in compaction_failed {
        let id = message_id(&notice.position, HistoryNoticeError::MissingEventPrefix)?;
        let raw = compaction_failed_message(&id, notice.position.created_ms, &notice.execution)?;
        rows.push_rendered(notice.position.seq, id, raw);
    }
    for notice in config_ignored {
        let id = message_id(&notice.position, HistoryNoticeError::MissingEventPrefix)?;
        let raw =
            config_ignored_message(&id, notice.position.created_ms, &notice.key, &notice.reason)?;
        rows.push_rendered(notice.position.seq, id, raw);
    }
    for notice in notices {
        let id = message_id(&notice.position, HistoryNoticeError::MissingEventPrefix)?;
        let raw = notice_message(&id, notice.position.created_ms, &notice.unavailable)?;
        rows.push_rendered(notice.position.seq, id, raw);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_system_notice_keeps_the_wire_decoder_error() -> Result<(), String> {
        use std::error::Error;

        let malformed = json!({
            "type": "system",
            "id": "msg_notice",
            "time": {"created": 1},
            "text": 7,
        });
        let legacy = crate::application::decode::<grapt_api::wire::SessionMessageSystemDto>(
            malformed.clone(),
        )
        .err()
        .ok_or("legacy decoder accepted a numeric notice body")?;
        let error = system_row(malformed)
            .err()
            .ok_or("numeric notice body was accepted")?;
        assert!(matches!(error, HistoryNoticeError::Decode(_)));
        let source = error
            .source()
            .and_then(|cause| cause.downcast_ref::<serde_json::Error>());
        assert!(source.is_some_and(serde_json::Error::is_data));
        assert_eq!(error.to_string(), legacy.to_string());
        Ok(())
    }

    /// Two polls of one Session with the same skipped
    /// kinds report once; a new kind set, or another Session, reports again.
    #[test]
    fn skipped_notice_kinds_are_reported_once_per_session_and_kinds() -> Result<(), String> {
        let skipped = |kind: &str, count| grapt_session::notice::SkippedKind {
            kind: kind.to_owned(),
            count,
        };
        let one: SessionId = "ses_skipped_one".parse().map_err(|_| "session id")?;
        let two: SessionId = "ses_skipped_two".parse().map_err(|_| "session id")?;
        let mut seen = std::collections::BTreeSet::new();
        let first = skipped_notice_line(&one, &[skipped("later", 1)], &mut seen);
        assert_eq!(
            first.as_deref(),
            Some("session ses_skipped_one: skipped notices of unknown kinds: \"later\" x1")
        );
        assert_eq!(
            skipped_notice_line(&one, &[skipped("later", 2)], &mut seen),
            None,
            "a second poll repeated the line"
        );
        assert!(
            skipped_notice_line(&one, &[skipped("later", 2), skipped("newer", 1)], &mut seen)
                .is_some()
        );
        assert!(skipped_notice_line(&two, &[skipped("later", 1)], &mut seen).is_some());
        assert_eq!(skipped_notice_line(&two, &[], &mut seen), None);
        Ok(())
    }

    /// kind sets are keyed exactly, so a
    /// delimiter in a name cannot make two sets alike, and a name with a
    /// newline or control character still yields one printable line.
    #[test]
    fn skipped_kind_names_are_keyed_exactly_and_shown_on_one_line() -> Result<(), String> {
        let kind = |name: &str| grapt_session::notice::SkippedKind {
            kind: name.to_owned(),
            count: 1,
        };
        let session: SessionId = "ses_skipped_delimiters".parse().map_err(|_| "session id")?;
        let mut seen = std::collections::BTreeSet::new();
        assert!(skipped_notice_line(&session, &[kind("a"), kind("b,c")], &mut seen).is_some());
        assert!(
            skipped_notice_line(&session, &[kind("a,b"), kind("c")], &mut seen).is_some(),
            "a delimiter made two kind sets alike"
        );
        let line = skipped_notice_line(&session, &[kind("x\ny\u{7}")], &mut seen)
            .ok_or("a new kind set was not reported")?;
        assert!(
            !line.chars().any(char::is_control),
            "the line is not one printable line: {line:?}"
        );
        Ok(())
    }

    /// A not-run-yet row names its queued prompt, so a client that never
    /// sees the prompt in history finds the notice by its id.
    #[test]
    fn a_not_run_yet_row_names_its_queued_prompt() -> Result<(), String> {
        let queued: MessageId = "msg_queued_row".parse().map_err(|_| "message id")?;
        let row = not_run_yet_message("msg_notice_row", 7, &queued, "the reason")
            .map_err(|error| error.to_string())?;
        let value: serde_json::Value = serde_json::from_str(&row).map_err(|e| e.to_string())?;
        assert_eq!(value["metadata"]["notRunYet"], true);
        assert_eq!(value["metadata"]["messageID"], "msg_queued_row");
        assert_eq!(value["text"], not_run_yet_text("the reason"));
        Ok(())
    }
}
