//! Durable subagent lifecycle primitives shared below `application` and `subagent`.

use std::sync::Arc;

use grapt_session::subagent::{
    service as subagent_service, ChildOperationContext, OperationStatus, SubagentCancelReason,
    SubagentMode, SubagentTerminal,
};
use grapt_store::artifact::{
    ArtifactKind, ArtifactStore, CaptureBound, FilesystemArtifactStore, Sensitivity,
};
use grapt_store::{OsRandomIds, SystemClock};
use grapt_types::{
    CasOutcome, ClockAuthority, DeterministicAuthorities, ExecutionId, RuntimeGeneration,
    SessionId, SubagentOperationId,
};
use tokio::sync::{watch, Mutex};
use tokio::task::JoinSet;

use crate::execution_types::{SpawnCloseError, SpawnSettlementError, SpawnSettlementWriteError};

/// The most bytes of one child's answer its parent is given.
///
/// The whole answer is in the artifact and the child's own Session; this
/// bounds only what the operation row and the parent's mail carry. Eight
/// results, the most one Step presents, stay far below the mail's own bound.
const MAX_PROJECTION_BYTES: usize = 16 * 1_024;

/// `answer` as its parent reads it: whole, or its beginning and its end around
/// a note of what was left out. A report's conclusion comes last, so the
/// middle is what goes, and never without saying so.
fn projection(child: &SessionId, answer: &str) -> String {
    let total = answer.len();
    if total <= MAX_PROJECTION_BYTES {
        return answer.to_owned();
    }
    let mut place = format!("child session {child}");
    if place.len() > MAX_PROJECTION_BYTES / 2 {
        // An id that would crowd the report out names nothing useful.
        place = "the child session".to_owned();
    }
    let note = |omitted: usize| {
        format!(
            "\n\n[... truncated {omitted} of {total} bytes here; the full report is in {place} ...]\n\n"
        )
    };
    // Sized by the longest note it could need.
    let kept = MAX_PROJECTION_BYTES.saturating_sub(note(total).len()) / 2;
    let (head, _) = answer.split_at(answer.floor_char_boundary(kept));
    let (_, tail) = answer.split_at(answer.ceil_char_boundary(total - kept));
    let note = note(total - head.len() - tail.len());
    format!("{head}{note}{tail}")
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ChildControlError {
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Store(#[from] subagent_service::SubagentError),
    #[error("subagent operation {} already has its initial prompt", .0.as_str())]
    InitialPromptClaimed(SubagentOperationId),
    #[error("subagent operation {} disappeared between reading and claiming it", .0.as_str())]
    OperationDisappeared(SubagentOperationId),
    #[error("the subagent outcome is ambiguous; resolve it before prompting")]
    Ambiguous,
    #[error("the subagent was lost with its runtime; start a successor instead")]
    ProcessLost,
    #[error("the subagent is starting; retry once it is running")]
    Starting,
    #[error("the subagent belongs to an earlier runtime; resume it before prompting")]
    EarlierRuntime,
    #[error("the subagent is starting or settling; retry once its status changes")]
    ExecutionAbsent,
    #[error("the target is not a direct child of this session")]
    NotDirectChild,
    #[error("the child's cancellation could not be recorded")]
    CancellationNotRecorded,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ChildOutputError {
    #[error("the child output capture bound is zero")]
    ZeroCaptureBound,
    #[error("the child's output could not be captured: {0:?}")]
    Capture(#[source] grapt_store::artifact::CaptureError),
    #[error("the child's output did not verify: {0:?}")]
    Verify(#[source] grapt_session::subagent::OutputVerificationError),
}

/// What a child run BECAME, as a value rather than as a sentence.
#[derive(Debug)]
pub(crate) enum ChildOutcome {
    /// The child settled `Ended` and said something.
    Answered(String),
    /// The parent stopped: interrupted, or its execution ended under it.
    Cancelled(String),
    /// The child outlived its budget and was stopped for it. Nobody interrupted it.
    Budget(String),
    /// Anything else â€” the child's own failure, an unsettled Step, a refusal.
    Failed(String),
}

impl ChildOutcome {
    /// The reason text, for the tool's own failure detail.
    pub(crate) fn reason(&self) -> &str {
        match self {
            Self::Answered(text) => text,
            Self::Cancelled(reason) | Self::Budget(reason) | Self::Failed(reason) => reason,
        }
    }

    /// The same outcome with its reason masked. An answer is the child's work,
    /// not a diagnostic, and passes unchanged.
    pub(crate) fn masked(self, mask: impl FnOnce(&str) -> String) -> Self {
        match self {
            Self::Answered(text) => Self::Answered(text),
            Self::Cancelled(reason) => Self::Cancelled(mask(&reason)),
            Self::Budget(reason) => Self::Budget(mask(&reason)),
            Self::Failed(reason) => Self::Failed(mask(&reason)),
        }
    }
}

#[derive(Debug)]
pub(crate) enum SpawnStartError {
    Shutdown,
    Capacity,
}

/// Bounds unsettled spawns and joins them after shutdown has drained the
/// prompt tasks that hold their tool-side handles.
pub(crate) struct SpawnCustody {
    tasks: Mutex<Option<JoinSet<Result<(), SpawnSettlementError>>>>,
    closing: watch::Sender<bool>,
}

impl SpawnCustody {
    pub(crate) fn new() -> Self {
        Self {
            tasks: Mutex::new(Some(JoinSet::new())),
            closing: watch::channel(false).0,
        }
    }

    pub(crate) fn subscribe_closing(&self) -> watch::Receiver<bool> {
        self.closing.subscribe()
    }

    pub(crate) async fn start(
        &self,
        work: impl std::future::Future<Output = Result<(), SpawnSettlementError>> + Send + 'static,
    ) -> Result<(), SpawnStartError> {
        let mut held = self.tasks.lock().await;
        let tasks = held.as_mut().ok_or(SpawnStartError::Shutdown)?;
        while let Some(outcome) = tasks.try_join_next() {
            if let Err(error) = outcome
                .map_err(SpawnCloseError::Join)
                .and_then(|done| done.map_err(SpawnCloseError::Settlement))
            {
                crate::diagnostics::report(error.to_string());
            }
        }
        if tasks.len() >= grapt_engine::wake_custody::MAX_ACTIVE_EXECUTIONS {
            return Err(SpawnStartError::Capacity);
        }
        tasks.spawn(work);
        Ok(())
    }

    pub(crate) async fn close(&self) -> Result<(), SpawnCloseError> {
        let Some(mut tasks) = self.tasks.lock().await.take() else {
            return Ok(());
        };
        self.closing.send_replace(true);
        let mut result = Ok(());
        while let Some(outcome) = tasks.join_next().await {
            if let Err(error) = outcome
                .map_err(SpawnCloseError::Join)
                .and_then(|done| done.map_err(SpawnCloseError::Settlement))
            {
                crate::diagnostics::report(error.to_string());
                result = Err(error);
            }
        }
        result
    }
}

/// Take this process's runtime generation, and settle what the last one left.
pub(crate) fn adopt_runtime(
    gateway: &grapt_session::inbox::InboxGateway,
    now_ms: i64,
) -> Result<RuntimeGeneration, ChildControlError> {
    gateway.exclusive_blocking(move |inbox| {
        subagent_service::ensure_schema_on(inbox.store())?;
        let generation = subagent_service::next_generation_on(inbox.store())?;
        subagent_service::settle_dead_generation_on(inbox.store_mut(), generation, now_ms)?;
        subagent_service::cancel_stale_followups_on(inbox.store_mut(), generation, now_ms)?;
        Ok(generation)
    })?
}

/// Only the initial tool submission claims the operation. Its answer and
/// cancellation are bound to the execution minted by that caller.
pub(crate) fn claim_single_prompt(
    gateway: &grapt_session::inbox::InboxGateway,
    clock: &SystemClock,
    generation: RuntimeGeneration,
    session: &SessionId,
) -> Result<(), ChildControlError> {
    let now = clock.now().as_millis();
    let session = session.clone();
    gateway.exclusive_blocking(move |inbox| {
        let Some((operation, _status)) =
            subagent_service::child_operation_on(inbox.store(), &session)?
        else {
            return Ok(());
        };
        // Claim under this process's generation so a restart can
        // distinguish live operations from those a dead runtime left.
        match subagent_service::start_on(inbox.store_mut(), &operation, generation, now)? {
            CasOutcome::Applied => Ok(()),
            CasOutcome::AlreadyTerminal => Err(ChildControlError::InitialPromptClaimed(operation)),
            CasOutcome::NotLive => Err(ChildControlError::OperationDisappeared(operation)),
        }
    })?
}

/// Human input uses the normal Session inbox once initial custody is claimed.
/// Never let it race the tool for the operation's first execution.
pub(crate) fn allow_human_prompt(
    gateway: &grapt_session::inbox::InboxGateway,
    runtime_generation: RuntimeGeneration,
    has_live_execution: impl FnOnce() -> bool + Send + 'static,
    session: &SessionId,
) -> Result<(), ChildControlError> {
    let target = session.clone();
    gateway.exclusive_blocking(move |inbox| {
        let context = subagent_service::child_context_on(inbox.store(), &target)?;
        match context.map(|context| context.status) {
            Some(OperationStatus::ExternallyAmbiguous(_)) => Err(ChildControlError::Ambiguous),
            Some(OperationStatus::Terminal(SubagentTerminal::Cancelled(
                SubagentCancelReason::ProcessLoss,
            ))) => Err(ChildControlError::ProcessLost),
            Some(OperationStatus::Admitted) => Err(ChildControlError::Starting),
            Some(OperationStatus::Running(generation)) if generation != runtime_generation => {
                Err(ChildControlError::EarlierRuntime)
            }
            Some(OperationStatus::Running(_)) if !has_live_execution() => {
                Err(ChildControlError::ExecutionAbsent)
            }
            Some(OperationStatus::Running(_) | OperationStatus::Terminal(_)) | None => Ok(()),
        }
    })?
}

/// Resolve a direct child for interruption, cancelling an unclaimed prompt
/// while the same writer excludes `claim_single_prompt`.
pub(crate) fn interrupt_target_context(
    gateway: &grapt_session::inbox::InboxGateway,
    clock: &Arc<SystemClock>,
    wake_slots: &Arc<grapt_engine::wake_custody::WakeSlots>,
    parent: &SessionId,
    child: &SessionId,
) -> Result<ChildOperationContext, ChildControlError> {
    let clock = Arc::clone(clock);
    let wake_slots = Arc::clone(wake_slots);
    let parent = parent.clone();
    let child = child.clone();
    gateway.exclusive_blocking(move |inbox| {
        let context = subagent_service::child_context_on(inbox.store(), &child)?
            .filter(|context| context.parent == parent)
            .ok_or(ChildControlError::NotDirectChild)?;
        // The writer orders this cancellation against every followup claim.
        subagent_service::cancel_child_followups_on(
            inbox.store_mut(),
            &child,
            clock.now().as_millis(),
        )?;
        wake_slots.cancel_waiters(&child);
        if context.status == OperationStatus::Admitted {
            let now = clock.now().as_millis();
            let settled = subagent_service::settle_admitted_on(
                inbox.store_mut(),
                &context.operation,
                &SubagentTerminal::Cancelled(SubagentCancelReason::Interrupted),
                now,
            )?;
            if settled != CasOutcome::Applied {
                return Err(ChildControlError::CancellationNotRecorded);
            }
        }
        Ok(context)
    })?
}

/// Record what the child's run actually became.
pub(crate) fn settle(
    gateway: &grapt_session::inbox::InboxGateway,
    clock: &SystemClock,
    agent_activity: &watch::Sender<()>,
    operation: &SubagentOperationId,
    terminal: &SubagentTerminal,
) -> Result<(), SpawnSettlementWriteError> {
    let now = clock.now().as_millis();
    let operation = operation.clone();
    let terminal = terminal.clone();
    gateway
        .exclusive_blocking(move |inbox| {
            subagent_service::settle_on(inbox.store_mut(), &operation, &terminal, now)
                .map_err(SpawnSettlementWriteError::Store)?;
            Ok::<_, SpawnSettlementWriteError>(())
        })
        .map_err(SpawnSettlementWriteError::Gateway)??;
    agent_activity.send_replace(());
    Ok(())
}

/// The verified, artifact-backed terminal for a child that answered.
pub(crate) fn completed(
    store: &FilesystemArtifactStore,
    child: &SessionId,
    answer: &str,
) -> Result<SubagentTerminal, ChildOutputError> {
    let bound = CaptureBound::new(grapt_runtime::MAX_BLOCK_CAPTURE_BYTES, 64 * 1_024)
        .ok_or(ChildOutputError::ZeroCaptureBound)?;
    let captured = store
        .capture(
            std::io::Cursor::new(answer.as_bytes().to_vec()),
            bound,
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        )
        .map_err(ChildOutputError::Capture)?;

    let output = grapt_session::subagent::ArtifactBackedOutput::verify(
        store,
        captured.reference().clone(),
        captured.disposition(),
        projection(child, answer),
        MAX_PROJECTION_BYTES as u64,
    )
    .map_err(ChildOutputError::Verify)?;
    Ok(SubagentTerminal::Completed { output })
}

pub(crate) fn child_output_for_execution(
    gateway: &grapt_session::inbox::InboxGateway,
    clock: &Arc<SystemClock>,
    ids: &Arc<OsRandomIds>,
    child: &SessionId,
    execution: &ExecutionId,
    render_assistant: impl FnOnce(
        &SessionId,
        &grapt_session::AssistantMessage,
    ) -> Result<String, ChildOutcome>,
) -> Result<String, ChildOutcome> {
    let (owner, closed) = (child.clone(), execution.clone());
    let observations = gateway
        .exclusive_blocking(move |inbox| {
            grapt_session::execution::read(inbox.store().connection(), &owner, &closed)
        })
        .map_err(|error| ChildOutcome::Failed(error.to_string()))?
        .map_err(|error| ChildOutcome::Failed(error.to_string()))?;
    let [started, terminal] = observations.as_slice() else {
        return Err(ChildOutcome::Failed(
            "the child has no closed execution observation".into(),
        ));
    };
    if terminal.outcome == Some(grapt_session::execution::Outcome::Interrupted) {
        let limit = Some(grapt_session::execution::InterruptionReason::TimeLimit);
        return Err(if terminal.interruption == limit {
            ChildOutcome::Budget("the child was stopped at its time limit".into())
        } else {
            ChildOutcome::Cancelled("the child execution was interrupted".into())
        });
    }
    let candidate = message_history(gateway, clock, ids, child)?
        .into_iter()
        .rfind(|message| {
            message.opened_at_seq > started.position.seq
                && message.opened_at_seq < terminal.position.seq
        });
    if let Some(grapt_session::StepTerminal::Failed { reason }) = candidate
        .as_ref()
        .and_then(|message| message.terminal.as_ref())
    {
        let detail = format!("the child did not succeed: {reason:?}");
        return Err(
            if matches!(reason, grapt_types::StepTerminalReason::Interrupted { .. }) {
                ChildOutcome::Cancelled(detail)
            } else {
                ChildOutcome::Failed(detail)
            },
        );
    }
    match terminal.outcome {
        Some(grapt_session::execution::Outcome::Succeeded) => {}
        Some(grapt_session::execution::Outcome::Interrupted) => {
            return Err(ChildOutcome::Cancelled(
                "the child execution was interrupted".into(),
            ))
        }
        Some(grapt_session::execution::Outcome::Failed) => {
            return Err(ChildOutcome::Failed(
                terminal
                    .failure
                    .as_ref()
                    .map_or("the child execution failed", |failure| {
                        failure.message.as_str()
                    })
                    .to_owned(),
            ))
        }
        None => {
            return Err(ChildOutcome::Failed(
                "the child execution never settled".into(),
            ))
        }
    }
    let candidate = candidate.ok_or_else(|| {
        ChildOutcome::Failed("the child opened no Step in its own execution".into())
    })?;
    if !matches!(
        &candidate.terminal,
        Some(grapt_session::StepTerminal::Ended { .. })
    ) {
        return Err(ChildOutcome::Failed(
            "the child's final Step did not end successfully".into(),
        ));
    }
    let rendered = render_assistant(child, &candidate)?;
    let value = serde_json::from_str(&rendered)
        .map_err(|error| ChildOutcome::Failed(format!("child answer: {error}")))?;
    Ok(assistant_text(&value))
}

/// What a child that did not answer had written: its steps' text, oldest first,
/// masked and bounded like any report. The text of a step that failed by itself
/// is left out; it stays in the child's Session.
pub(crate) fn partial_report(
    gateway: &grapt_session::inbox::InboxGateway,
    clock: &Arc<SystemClock>,
    ids: &Arc<OsRandomIds>,
    child: &SessionId,
    read_text: impl Fn(&grapt_types::ArtifactRef) -> Result<String, ChildOutcome>,
    mask: impl FnOnce(&str) -> String,
) -> Result<String, ChildOutcome> {
    let mut steps = Vec::new();
    for message in message_history(gateway, clock, ids, child)? {
        let written = match &message.terminal {
            None | Some(grapt_session::StepTerminal::Ended { .. }) => true,
            Some(grapt_session::StepTerminal::Failed { reason }) => {
                matches!(reason, grapt_types::StepTerminalReason::Interrupted { .. })
            }
        };
        let Some(content) = message.content.filter(|_| written) else {
            continue;
        };
        let mut text = String::new();
        for held in content.items() {
            if matches!(held.item.kind(), grapt_types::ContentKind::Text) {
                text.push_str(&read_text(held.item.payload())?);
            }
        }
        if !text.trim().is_empty() {
            steps.push(text);
        }
    }
    if steps.is_empty() {
        return Ok(
            "No assistant text to report. The child session holds everything it did.".to_owned(),
        );
    }
    // Masked whole, so the cut below can never split a private value.
    Ok(projection(child, &mask(&steps.join("\n\n"))))
}

/// What the child said, read from its own durable history.
pub(crate) fn child_output(
    gateway: &grapt_session::inbox::InboxGateway,
    clock: &Arc<SystemClock>,
    ids: &Arc<OsRandomIds>,
    child: &SessionId,
    admitted_seq: u64,
    mode: SubagentMode,
    render_assistant: impl FnOnce(
        &SessionId,
        &grapt_session::AssistantMessage,
    ) -> Result<String, ChildOutcome>,
) -> Result<String, ChildOutcome> {
    if let Some(reason) = capacity_failure_after_admission(gateway, child, admitted_seq)? {
        return Err(ChildOutcome::Failed(reason));
    }
    let candidate = message_history(gateway, clock, ids, child)?
        .into_iter()
        .rfind(|message| message.opened_at_seq > admitted_seq);
    let Some(candidate) = candidate else {
        return Err(ChildOutcome::Failed(format!(
            "the child opened no Step after admission {admitted_seq}"
        )));
    };
    match &candidate.terminal {
        Some(grapt_session::StepTerminal::Ended { .. }) => {}
        Some(grapt_session::StepTerminal::Failed { reason }) => {
            let detail = format!("the child did not succeed: {reason:?}");
            return Err(
                if matches!(reason, grapt_types::StepTerminalReason::Interrupted { .. }) {
                    ChildOutcome::Cancelled(detail)
                } else {
                    ChildOutcome::Failed(detail)
                },
            );
        }
        None => {
            return Err(ChildOutcome::Failed(format!(
                "the child's Step {} never settled",
                candidate.message.as_str()
            )))
        }
    }
    let rendered = render_assistant(child, &candidate)?;
    let row: serde_json::Value =
        serde_json::from_str(&rendered).map_err(|error| ChildOutcome::Failed(error.to_string()))?;
    let text = assistant_text(&row);
    if mode == SubagentMode::Foreground && text.trim().is_empty() {
        return Err(ChildOutcome::Failed(format!(
            "the child's Step {} settled without producing an answer",
            candidate.message.as_str()
        )));
    }
    Ok(text)
}

fn capacity_failure_after_admission(
    gateway: &grapt_session::inbox::InboxGateway,
    child: &SessionId,
    admitted_seq: u64,
) -> Result<Option<String>, ChildOutcome> {
    let owner = child.clone();
    let failures = gateway
        .exclusive_blocking(move |inbox| {
            grapt_session::execution::failures(inbox.store().connection(), &owner)
        })
        .map_err(|error| ChildOutcome::Failed(error.to_string()))?
        .map_err(|error| ChildOutcome::Failed(error.to_string()))?;
    Ok(failures
        .into_iter()
        .rev()
        .filter(|row| row.position.seq > admitted_seq)
        .filter_map(|row| row.failure)
        .find(|failure| matches!(failure.name.as_str(), "ProviderCapacity" | "ContextLimit"))
        .map(|failure| failure.message))
}

fn message_history(
    gateway: &grapt_session::inbox::InboxGateway,
    clock: &Arc<SystemClock>,
    ids: &Arc<OsRandomIds>,
    child: &SessionId,
) -> Result<Vec<grapt_session::AssistantMessage>, ChildOutcome> {
    let (clock, ids, owner) = (Arc::clone(clock), Arc::clone(ids), child.clone());
    gateway
        .exclusive_blocking(move |inbox| {
            let authorities = DeterministicAuthorities::new(&*clock, &*ids);
            grapt_runtime::SessionPorts::new(inbox, &authorities)
                .history(&owner)
                .map_err(|error| error.to_string())
        })
        .map_err(|error| ChildOutcome::Failed(error.to_string()))?
        .map_err(ChildOutcome::Failed)
}

/// The TEXT parts of one assistant row, joined.
pub(crate) fn assistant_text(row: &serde_json::Value) -> String {
    row.get("content")
        .and_then(serde_json::Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|part| part.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_projection_keeps_both_ends_inside_its_bound() -> Result<(), grapt_types::IdError> {
        for id in [1, 4_000, 20_000] {
            let child: SessionId = format!("ses_{}", "x".repeat(id)).parse()?;
            let place = match id {
                20_000 => "the child session".to_owned(),
                _ => format!("child session {child}"),
            };
            for whole in [0, MAX_PROJECTION_BYTES] {
                let answer = "a".repeat(whole);
                assert_eq!(projection(&child, &answer), answer);
            }
            let ascii = format!("start{}end", "a".repeat(MAX_PROJECTION_BYTES - 7));
            assert_eq!(ascii.len(), MAX_PROJECTION_BYTES + 1);
            for (answer, start, end) in [
                (ascii, "start", "end"),
                ("\u{1F600}".repeat(5_000), "\u{1F600}", "\u{1F600}"),
            ] {
                let cut = projection(&child, &answer);
                assert!(cut.len() <= MAX_PROJECTION_BYTES, "{}", cut.len());
                assert!(cut.starts_with(start) && cut.ends_with(end));
                assert!(cut.contains(&format!("is in {place} ...]")));
            }
        }
        Ok(())
    }
}
