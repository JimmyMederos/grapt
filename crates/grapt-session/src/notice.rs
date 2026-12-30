//! Durable notices about a Session's turns. Public examples include the
//! MCP servers (or the MCP configuration) a turn could not use; a prompt
//! that was admitted but not run yet because something blocked its turn
//! before it began (it stays queued for the Session's next turn); an
//! execution that stopped because the model kept repeating what its context
//! already summarized until the context was full; and a config key the
//! Session's configuration sets that Grapt accepts but does not apply, named
//! once per Session per key.
//!
//! A notice is recorded only when the set CHANGES from the Session's last
//! one, read back from the log, so an unchanged breakage is announced once
//! however many turns or restarts follow, and a fix is announced once as an
//! empty set. Private turn annotations are projected only into coding requests.
//!
//! A notice of a kind this build does not know (a later build wrote it) is
//! informational, so the reader skips it instead of refusing the Session's
//! notices, and reports it as skipped: counted by kind, never silently lost.
//! Only a string kind can be unknown: a row with no kind, a kind of any
//! other JSON type, or a malformed row still refuses.
#[derive(Debug, thiserror::Error)]
pub enum NoticeError {
    #[error("{0}")]
    ObservedFailure(#[from] grapt_store::event::session_step_observed::PayloadError),
    #[error("{0}")]
    LegacyFailure(#[from] grapt_store::event::session_step_failed::PayloadError),

    #[error("{0}")]
    Sqlite(#[source] rusqlite::Error),
    #[error("{0}")]
    MalformedStoredJson(#[source] rusqlite::Error),
    #[error("{0}")]
    Write(#[from] grapt_store::WriteError),
    #[error("{0}")]
    Session(#[from] crate::SessionStoreError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Identity(#[from] grapt_types::IdError),
    #[error("{0}")]
    Range(#[from] std::num::TryFromIntError),
    #[error("{0}")]
    Execution(#[from] crate::execution::ExecutionError),
    #[error("{0}")]
    Visibility(#[from] grapt_store::history_visibility::VisibilityError),
    #[error("{0}")]
    Bound(&'static str),
    #[error("{0}")]
    Conflict(&'static str),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("{0}")]
    MissingEvidence(&'static str),
    #[error("{0}")]
    Unsupported(&'static str),
    #[error("Step failure notice identity or code is invalid")]
    InvalidStepFailure,
    #[error("invalid notice execution")]
    InvalidStepExecution,
    #[error("invalid notice Step")]
    InvalidStep,
    #[error("retry diagnostic contains a provider reset")]
    RetryHasReset,
    #[error("retry diagnostic has no classes")]
    RetryMissingClasses,
    #[error("retry diagnostic has no count")]
    RetryMissingCount,
    #[error("retry diagnostic count or bound is invalid")]
    RetryCountBound,
    #[error("retry diagnostic class or last class is invalid")]
    RetryClass,
    #[error("admission diagnostic carries provider coordinates")]
    AdmissionHasProviderCoordinates,
    #[error("admission diagnostic coordinate is invalid")]
    AdmissionCoordinate,
    #[error("admission diagnostic coordinate is misplaced")]
    MisplacedAdmissionCoordinate,
    #[error("provider limit diagnostic coordinates are invalid")]
    ProviderLimitCoordinates,
    #[error("provider reset is outside the supported range")]
    ProviderResetRange,
    #[error("usage diagnostic contains retry coordinates")]
    UsageHasRetryCoordinates,
    #[error("usage diagnostic contains a provider reset")]
    UsageHasReset,
    #[error("{kind} notice identity is invalid")]
    InvalidIdentity { kind: String },
    #[error("{kind} notice time is negative")]
    NegativeTime { kind: String },
}

impl From<rusqlite::Error> for NoticeError {
    fn from(source: rusqlite::Error) -> Self {
        if crate::stored_json::is_malformed(&source) {
            Self::MalformedStoredJson(source)
        } else {
            Self::Sqlite(source)
        }
    }
}

use crate::{CommittedPosition, SessionStore};
use grapt_store::{AggregateId, EventStore};
use grapt_types::{DeterministicAuthorities, ExecutionId, SessionId};
use serde::{Deserialize, Serialize};

pub(crate) mod interrupted_turn;

mod provider_error_detail;
use provider_error_detail::PROVIDER_ERROR_DETAIL;
pub use provider_error_detail::{
    provider_error_detail_notices, record_provider_error_detail, ProviderErrorDetailNotice,
    ProviderErrorOutcome,
};
mod lifecycle_hook;
use lifecycle_hook::LIFECYCLE_HOOK;
pub use lifecycle_hook::{
    lifecycle_hook_notices, record_input_lifecycle_hook, record_lifecycle_hook,
    record_session_lifecycle_hook, LifecycleEvent, LifecycleHookNotice, LifecycleHookScope,
    MAX_HOOK_RESULT_BYTES,
};
mod advisory;
use advisory::{
    compaction_failed_notices_at, config_ignored_notices_at, context_repeated_notices_at,
    not_run_yet_notices_at,
};
pub use advisory::{
    record_compaction_failed, record_config_ignored, record_context_repeated, record_not_run_yet,
    CompactionFailed, ConfigIgnored, ContextRepeated, NotRunYet,
};
mod context_trim;
mod query;
pub(crate) use query::{append_in, kind_rows_at, matching_rows};
use query::{bounded, conversation_rows, cut_to_bytes, valid_text};
pub use query::{
    MAX_NOTICES, MAX_NOTICE_DATA_BYTES, MAX_NOTICE_TEXT_BYTES, MAX_SKIPPED_KINDS,
    MAX_SKIPPED_KIND_BYTES, MAX_UNAVAILABLE,
};
mod sandbox_worktree_config;
mod tool_excluded;
pub mod turn_context;
use context_trim::CONTEXT_TRIMMED;
pub use context_trim::{record_context_trimmed, ContextEstimate, ContextTrimNotice};
pub use tool_excluded::{record_tool_excluded, ExcludedTool, ToolExcludedNotice};
mod body_limit;
mod step_failure;
mod token_calibration;
use body_limit::BODY_LIMIT;
pub use body_limit::{latest_body_limits, record_body_limits, BodyLimit, MAX_BODY_LIMITS};
use sandbox_worktree_config::SANDBOX_WORKTREE_CONFIG;
pub use sandbox_worktree_config::{record_sandbox_worktree_config, SandboxWorktreeConfigNotice};
use step_failure::STEP_FAILURE;
pub use step_failure::{record_step_failure, step_failure_notices, StepFailureNotice};
use token_calibration::TOKEN_CALIBRATION;
pub use token_calibration::{
    latest_token_calibration, record_token_calibration, CalibrationAnchor, CalibrationTarget,
    TokenCalibration,
};

const MCP_UNAVAILABLE: &str = "mcp-unavailable";
const NOT_RUN_YET: &str = "not-run-yet";
const CONTEXT_REPEATED: &str = "context-repeated";
const CONFIG_IGNORED: &str = "config-ignored";
const COMPACTION_FAILED: &str = "compaction-failed";
/// One source a turn could not use, and why, in product words.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Unavailable {
    pub source: String,
    pub reason: String,
}

impl Unavailable {
    /// Both parts cut to their byte bound on a character boundary, with
    /// control characters (which only escape larger and display as
    /// nothing) replaced by spaces.
    pub fn new(source: &str, reason: &str) -> Self {
        Self {
            source: bounded(source),
            reason: bounded(reason),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub position: CommittedPosition,
    pub execution: ExecutionId,
    /// Sorted; empty when it announces that every source is usable again.
    pub unavailable: Vec<Unavailable>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Data {
    #[serde(rename = "sessionID")]
    session: String,
    #[serde(rename = "executionID")]
    execution: String,
    kind: String,
    unavailable: Vec<Unavailable>,
}

/// Record the MCP sources `execution`'s turn could not use, unless that is
/// what the Session's last notice already says. `None` when nothing changed.
pub fn record_mcp_unavailable(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
    unavailable: Vec<Unavailable>,
) -> Result<Option<Notice>, NoticeError> {
    // The fields are public, so every entry is bounded here, at the one
    // write, however it was built.
    let mut unavailable: Vec<Unavailable> = unavailable
        .iter()
        .map(|entry| Unavailable::new(&entry.source, &entry.reason))
        .collect();
    unavailable.sort();
    unavailable.dedup();
    unavailable.truncate(MAX_UNAVAILABLE);
    if unavailable
        .iter()
        .any(|entry| entry.source.is_empty() || entry.reason.is_empty())
    {
        return Err(NoticeError::Invalid(
            "a notice names every source and its reason",
        ));
    }
    let aggregate = AggregateId::Session(session.clone());
    // Consume the already elected writer; a notice cannot elect ownership.
    let writer = store.fencing_token(&aggregate)?;
    let tx = store.governed_transaction()?;
    SessionStore::new(&tx).record(session)?;
    let last = latest(&tx, session)?;
    let unchanged = match &last {
        Some(last) => last.unavailable == unavailable,
        // Nothing to clear, so silence.
        None => unavailable.is_empty(),
    };
    if unchanged {
        return Ok(None);
    }
    let data = serde_json::to_value(Data {
        session: session.as_str().to_owned(),
        execution: execution.as_str().to_owned(),
        kind: MCP_UNAVAILABLE.to_owned(),
        unavailable: unavailable.clone(),
    })?;
    let position = append_in(&tx, aggregate, writer, authorities, &data)?;
    tx.commit()?.discard();
    Ok(Some(Notice {
        position,
        execution: execution.clone(),
        unavailable,
    }))
}

/// A prompt admitted but not run yet: its turn was blocked before it began,
/// and it stays queued for the Session's next turn.
/// The Session's newest not-run-yet notices, at most [`MAX_NOTICES`],
/// oldest first. A malformed row refuses.
pub fn not_run_yet_notices(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Vec<NotRunYet>, NoticeError> {
    not_run_yet_notices_at(connection, session, None)
}

/// The Session's newest context-repeated notices, at most [`MAX_NOTICES`],
/// oldest first. A malformed row refuses.
pub fn context_repeated_notices(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Vec<ContextRepeated>, NoticeError> {
    context_repeated_notices_at(connection, session, None)
}

/// The Session's newest compaction-failed notices, at most [`MAX_NOTICES`],
/// oldest first. A malformed row refuses.
pub fn compaction_failed_notices(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Vec<CompactionFailed>, NoticeError> {
    compaction_failed_notices_at(connection, session, None)
}

/// The Session's newest config-ignored notices, at most [`MAX_NOTICES`],
/// oldest first. A malformed row refuses.
pub fn config_ignored_notices(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Vec<ConfigIgnored>, NoticeError> {
    config_ignored_notices_at(connection, session, None)
}

fn latest(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Option<Notice>, NoticeError> {
    Ok(read(connection, session, 1)?.pop())
}

/// The Session's newest notices, at most [`MAX_NOTICES`], oldest first.
/// Every row is validated; a malformed one refuses rather than vanishing.
pub fn notices(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Vec<Notice>, NoticeError> {
    read(connection, session, MAX_NOTICES)
}

/// Notices of one kind this build does not know, skipped by a read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedKind {
    /// The kind name, cut to [`MAX_SKIPPED_KIND_BYTES`].
    pub kind: String,
    pub count: u64,
}

/// Every notice a transcript shows, and the unknown kinds a read skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoticeRead {
    pub mcp: Vec<Notice>,
    pub not_run_yet: Vec<NotRunYet>,
    pub context_repeated: Vec<ContextRepeated>,
    pub config_ignored: Vec<ConfigIgnored>,
    pub compaction_failed: Vec<CompactionFailed>,
    pub context_trimmed: Vec<ContextTrimNotice>,
    pub provider_error_detail: Vec<ProviderErrorDetailNotice>,
    /// At most [`MAX_SKIPPED_KINDS`], by name.
    pub skipped: Vec<SkippedKind>,
    pub step_failure: Vec<StepFailureNotice>,
    pub lifecycle_hook: Vec<LifecycleHookNotice>,
    pub sandbox_worktree_config: Vec<SandboxWorktreeConfigNotice>,
    /// Turns a service stop cut short, newest last.
    pub interrupted_turn: Vec<interrupted_turn::InterruptedTurn>,
    /// Definitions a request had to leave out, newest last.
    pub tool_excluded: Vec<ToolExcludedNotice>,
}

/// [`notices`], [`not_run_yet_notices`], [`context_repeated_notices`],
/// [`config_ignored_notices`] and [`compaction_failed_notices`], with the
/// kinds the read skipped.
pub fn read_notices(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<NoticeRead, NoticeError> {
    Ok(NoticeRead {
        mcp: read(connection, session, MAX_NOTICES)?,
        not_run_yet: not_run_yet_notices(connection, session)?,
        context_repeated: context_repeated_notices(connection, session)?,
        config_ignored: config_ignored_notices(connection, session)?,
        compaction_failed: compaction_failed_notices(connection, session)?,
        context_trimmed: context_trim::at(connection, session, None)?,
        provider_error_detail: provider_error_detail_notices(connection, session)?,
        skipped: skipped(connection, session)?,
        step_failure: step_failure_notices(connection, session)?,
        lifecycle_hook: lifecycle_hook_notices(connection, session)?,
        sandbox_worktree_config: sandbox_worktree_config::at(connection, session, None)?,
        interrupted_turn: interrupted_turn::interrupted_turns(connection, session)?,
        tool_excluded: tool_excluded::at(connection, session, None)?,
    })
}

fn skipped(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Vec<SkippedKind>, NoticeError> {
    let visible = conversation_rows(connection, session)?;
    let mut query = connection
        .prepare(&format!(
            "SELECT substr(kind, 1, ?3), COUNT(*) FROM (
               SELECT json_extract(safe_data, '$.kind') AS kind,
                      json_type(safe_data, '$.kind') AS shape FROM (
                 SELECT CASE WHEN length(CAST(data AS BLOB)) <= {MAX_NOTICE_DATA_BYTES}
                        THEN CASE WHEN json_valid(data) THEN data END END AS safe_data
                 FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
                 AND type = 'session.notice.recorded.1' AND {visible}))
             WHERE shape = 'text' AND kind NOT IN (?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, '{turn_context}')
             GROUP BY kind ORDER BY kind LIMIT ?2", turn_context = turn_context::KIND
        ))
        ?;
    let limit = i64::try_from(MAX_SKIPPED_KINDS)?;
    let bytes = i64::try_from(MAX_SKIPPED_KIND_BYTES)?;
    let rows = query.query_map(
        (
            session.as_str(),
            limit,
            bytes,
            MCP_UNAVAILABLE,
            NOT_RUN_YET,
            CONTEXT_REPEATED,
            CONFIG_IGNORED,
            COMPACTION_FAILED,
            PROVIDER_ERROR_DETAIL,
            STEP_FAILURE,
            LIFECYCLE_HOOK,
            SANDBOX_WORKTREE_CONFIG,
            CONTEXT_TRIMMED,
            interrupted_turn::INTERRUPTED_TURN,
            TOKEN_CALIBRATION,
            BODY_LIMIT,
        ),
        |row| {
            Ok(SkippedKind {
                // SQL measures characters; the bound is bytes, cut whole.
                kind: cut_to_bytes(&row.get::<_, String>(0)?, MAX_SKIPPED_KIND_BYTES),
                count: u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
            })
        },
    )?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(NoticeError::from)
}

fn read(
    connection: &rusqlite::Connection,
    session: &SessionId,
    limit: usize,
) -> Result<Vec<Notice>, NoticeError> {
    read_at(connection, session, limit, None)
}

fn read_at(
    connection: &rusqlite::Connection,
    session: &SessionId,
    limit: usize,
    at: Option<u64>,
) -> Result<Vec<Notice>, NoticeError> {
    let at = at.map(i64::try_from).transpose()?;
    let visible = conversation_rows(connection, session)?;
    let mut query = connection.prepare(&format!(
        "SELECT CASE WHEN length(CAST(id AS BLOB)) <= 256 THEN id END, seq, created,
             CASE WHEN length(CAST(data AS BLOB)) <= ?3 THEN data END
             FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
             AND type = 'session.notice.recorded.1'
             AND NOT (coalesce(json_type(data, '$.kind'), '') = 'text'
                      AND json_extract(data, '$.kind') <> ?4)
             AND {visible} AND (?5 IS NULL OR seq = ?5) ORDER BY seq DESC LIMIT ?2"
    ))?;
    let limit = i64::try_from(limit)?;
    let mut rows = query.query((
        session.as_str(),
        limit,
        MAX_NOTICE_DATA_BYTES as i64,
        MCP_UNAVAILABLE,
        at,
    ))?;
    let mut notices = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let seq: i64 = row.get(1)?;
        let created_ms: i64 = row.get(2)?;
        let raw: String = row.get(3)?;
        let data: Data = serde_json::from_str(&raw)?;
        if data.session != session.as_str()
            || data.kind != MCP_UNAVAILABLE
            || created_ms < 0
            || data.unavailable.len() > MAX_UNAVAILABLE
            || !data.unavailable.windows(2).all(|pair| pair[0] < pair[1])
            || !data
                .unavailable
                .iter()
                .all(|entry| valid_text(&entry.source) && valid_text(&entry.reason))
        {
            return Err(NoticeError::Invalid(
                "notice identity or payload is invalid",
            ));
        }
        notices.push(Notice {
            position: CommittedPosition {
                event: id.parse()?,
                seq: u64::try_from(seq)?,
                created_ms,
            },
            execution: ExecutionId::new(data.execution)
                .ok_or(NoticeError::Invalid("invalid notice execution id"))?,
            unavailable: data.unavailable,
        });
    }
    notices.reverse();
    Ok(notices)
}

/// `data` is a fixed caller-owned SQL column, never user input. Unknown textual
/// kinds are advisory; malformed/oversized kinds still enter the strict decoder.
/// A [`TOKEN_CALIBRATION`] or [`BODY_LIMIT`] row is accounting, never history, whatever its size:
/// it is known by its parsed top-level `kind` alone. A row that does not parse
/// has no knowable kind, so it takes the strict path every malformed notice
/// takes rather than hiding a public notice that merely mentions the name.
pub fn public_notice_predicate(data: &str) -> String {
    let kinds = [
        MCP_UNAVAILABLE,
        NOT_RUN_YET,
        CONTEXT_REPEATED,
        CONFIG_IGNORED,
        COMPACTION_FAILED,
        PROVIDER_ERROR_DETAIL,
        STEP_FAILURE,
        LIFECYCLE_HOOK,
        SANDBOX_WORKTREE_CONFIG,
        CONTEXT_TRIMMED,
        interrupted_turn::INTERRUPTED_TURN,
        tool_excluded::TOOL_EXCLUDED,
    ]
    .map(|kind| format!("'{kind}'"))
    .join(",");
    let internal = format!(
        "json_valid({data}) AND json_extract({data}, '$.kind') IN ('{TOKEN_CALIBRATION}', '{BODY_LIMIT}', '{}')", turn_context::KIND
    );
    format!("CASE WHEN {internal} THEN 0 WHEN length(CAST({data} AS BLOB)) > {MAX_NOTICE_DATA_BYTES} THEN 1 WHEN NOT json_valid({data}) THEN 1 WHEN json_type({data}, '$.kind') IS NOT 'text' THEN 1 ELSE json_extract({data}, '$.kind') IN ({kinds}) END")
}

pub fn skipped_kinds(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Vec<SkippedKind>, NoticeError> {
    skipped(connection, session)
}

/// Every payload continues through its notice owner's existing decoder.
pub fn read_notice_at(
    connection: &rusqlite::Connection,
    session: &SessionId,
    sequence: grapt_types::EventSeq,
) -> Result<NoticeRead, NoticeError> {
    let sequence = sequence.value();
    let seq = i64::try_from(sequence)?;
    let kind: Option<String> = connection.query_row(
        &format!("SELECT CASE WHEN length(CAST(data AS BLOB)) <= {MAX_NOTICE_DATA_BYTES} THEN CASE WHEN length(CAST(json_extract(data, '$.kind') AS BLOB)) <= 256 THEN json_extract(data, '$.kind') END END FROM event WHERE aggregate_family='session' AND aggregate_id=?1 AND seq=?2 AND type='session.notice.recorded.1' LIMIT 1"),
        (session.as_str(), seq), |row| row.get(0))?;
    let mut notices = NoticeRead::default();
    match kind.as_deref() {
        Some(NOT_RUN_YET) => {
            notices.not_run_yet = not_run_yet_notices_at(connection, session, Some(sequence))?
        }
        Some(CONTEXT_REPEATED) => {
            notices.context_repeated =
                context_repeated_notices_at(connection, session, Some(sequence))?
        }
        Some(COMPACTION_FAILED) => {
            notices.compaction_failed =
                compaction_failed_notices_at(connection, session, Some(sequence))?
        }
        Some(CONTEXT_TRIMMED) => {
            notices.context_trimmed = context_trim::at(connection, session, Some(sequence))?;
        }
        Some(CONFIG_IGNORED) => {
            notices.config_ignored = config_ignored_notices_at(connection, session, Some(sequence))?
        }
        Some(PROVIDER_ERROR_DETAIL) => {
            notices.provider_error_detail =
                provider_error_detail::at(connection, session, sequence)?
        }
        Some(STEP_FAILURE) => {
            notices.step_failure = step_failure::at(connection, session, sequence)?
        }
        Some(LIFECYCLE_HOOK) => {
            notices.lifecycle_hook = lifecycle_hook::at(connection, session, Some(sequence))?
        }
        Some(SANDBOX_WORKTREE_CONFIG) => {
            notices.sandbox_worktree_config =
                sandbox_worktree_config::at(connection, session, Some(sequence))?
        }
        Some(interrupted_turn::INTERRUPTED_TURN) => {
            notices.interrupted_turn =
                interrupted_turn::interrupted_turns_at(connection, session, Some(sequence))?
        }
        Some(tool_excluded::TOOL_EXCLUDED) => {
            notices.tool_excluded = tool_excluded::at(connection, session, Some(sequence))?
        }
        _ => notices.mcp = read_at(connection, session, 1, Some(sequence))?,
    }
    Ok(notices)
}
