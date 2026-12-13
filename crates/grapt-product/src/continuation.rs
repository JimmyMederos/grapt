//! Durable reconstruction of one minimum-tool continuation.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use grapt_permission::PermissionEvent;
use grapt_provider::{
    CodexInputItem, CodexToolText, InputMessage, MessageRole, ToolName, MAX_CODEX_TOOL_TEXT_BYTES,
};
use grapt_session::inbox::{Inbox, InboxGateway, InboxSnapshotSource};
use grapt_session::SessionHistoryStore;
use grapt_store::artifact::{ArtifactStore, FilesystemArtifactStore, ReadBudget};
use grapt_store::event::session_tool_terminal::{self, StoredTerminal};
use grapt_store::session_event_queries::{scoped_rows, scoped_terminals, Scope, ScopedTerminal};
use grapt_store::write::EventStore;
use grapt_types::{CaptureDisposition, MessageId, SessionId, ToolCallId, ToolTerminalOutcome};

use crate::tools::{EDIT_TOOL, READ_TOOL, SHELL_TOOL, WRITE_TOOL};

pub(super) mod admission;
mod artifact_reads;
pub(crate) mod background;
mod compaction;
pub(super) mod compaction_recovery;
mod compatible_reasoning;
pub(crate) mod context_error;
use context_error::{Bound, ContextError};
mod effort;
mod history_tool;
mod mail;
pub(crate) mod output_recovery;
mod queries;
pub(super) use crate::application::orphaned_effects::{
    orphaned_nested, require_resolved_effects, OrphanScan,
};
use queries::effect_withheld;
pub(crate) mod files;
pub(crate) mod progress;
pub(crate) mod recent;
mod recovery_reference;
mod repetition;
mod request_context;
mod response_order;
mod retained;
mod retained_facts;
mod retained_users;
mod shell_preview;
mod structural;
mod summarization;
mod summary_owner;
#[cfg(test)]
mod test_support;
mod unknown_effects;
mod user_input;
mod user_shell;
use artifact_reads::{fetch_bytes, fetch_bytes_bounded, tool_artifact_read_bound, OutputReads};
pub(crate) use artifact_reads::{read_text as read_artifact_text, ArtifactReadError};
pub(super) use compaction::{CompactionAuthorities, ProductCompactor, REFUSED_SUMMARY};
#[cfg(test)]
use history_tool::history;
#[cfg(test)]
use history_tool::stored_outputs;
#[cfg(test)]
use history_tool::tool_projection;
pub(crate) use history_tool::{history_snapshot, project_tool, ToolHistoryError};
use history_tool::{stored_calls, stored_calls_for, stored_outputs_for, stored_outputs_projected};
#[cfg(test)]
pub(super) use test_support::promote_test_input;
#[cfg(test)]
pub(super) use test_support::TestContinuationScratch;

// Structural bounds are a safety net behind token admission.
const MAX_CONTINUATION_ROWS: usize = grapt_session::MAX_TOOL_CALL_PAGE_ROWS;
/// The most Responses reasoning one request carries back. Items are kept
/// oldest first, so a request's reasoning prefix never changes; past the
/// bound a newer item is not replayed.
const MAX_REASONING_REPLAY_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
struct PermissionCall {
    input: MessageId,
    call: ToolCallId,
    tool: ToolName,
}

#[derive(Debug)]
struct StoredCall {
    seq: u64,
    message: MessageId,
    call: ToolCallId,
    tool: Option<ToolName>,
    permission_tool: Option<ToolName>,
    arguments: CodexToolText,
    execution: grapt_types::ToolExecution,
    image_read: Option<LocalImageRead>,
}

/// Read provenance for public image causes, derived from durable identities.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LocalImageRead {
    Permission,
    ExplicitLocalIdentity,
}

#[derive(Debug)]
struct StoredOutput {
    seq: u64,
    call: ToolCallId,
    output: CodexToolText,
    error: Option<String>,
}

pub(crate) type ToolProjections =
    HashMap<ToolCallId, Result<ToolProjection, history_tool::ToolHistoryError>>;

#[derive(Debug)]
pub(crate) struct ToolProjection {
    pub(crate) execution: grapt_types::ToolExecution,
    pub(crate) name: String,
    pub(crate) permission_tool: Option<ToolName>,
    pub(crate) image_read: Option<LocalImageRead>,
    pub(crate) input: serde_json::Value,
    /// Why the stored arguments could not be read as an object, if they
    /// could not. A diagnostic about the call, never its outcome: `error`
    /// stays the tool's own terminal error.
    pub(crate) input_invalid: Option<String>,
    pub(crate) output: String,
    pub(crate) error: Option<String>,
    pub(crate) failure_reason: Option<grapt_types::ToolFailureReason>,
    pub(crate) settled: bool,
    /// Unsettled, and provably never ran: its permission was asked and never
    /// granted (see `effect_withheld`).
    pub(crate) never_ran: bool,
    pub(crate) progress: Option<grapt_api::wire::ToolProgressMetadata>,
    pub(crate) files: Vec<files::FinalFile>,
}

#[derive(Debug)]
pub(super) struct DurableContinuation {
    snapshots: Result<InboxSnapshotSource, grapt_store::gateway::GatewayError>,
    gateway: Arc<InboxGateway>,
    artifacts: Arc<FilesystemArtifactStore>,
    session: SessionId,
    input: MessageId,
    /// The target this execution plans for, shared with its compactor: a
    /// provider compaction is sent only to the target that produced it.
    redeemer: Arc<Mutex<Option<grapt_provider::CompactionTarget>>>,
    compatible_reasoning: Arc<Mutex<grapt_provider::CompatibleReasoningReplay>>,
    recovery: Option<compaction_recovery::Session>,
    /// The plans' admission snapshot, whose request bounds a summary of it.
    coverage: Option<admission::DiagnosisSlot>,
    background: Option<String>,
    /// Where a summary window starts when the history since the retained cut
    /// is past the read bounds: the newest bounded window, opening on an input.
    summary_floor: Option<std::num::NonZeroU64>,
}

/// The queries of one continuation running against a single scoped inbox.
#[derive(Debug)]
pub(crate) struct ContinuationRead<'a, 's> {
    continuation: &'a DurableContinuation,
    inbox: &'a grapt_session::inbox::SnapshotInbox<'s>,
}

struct RequestContext {
    current_input: u64,
    child_input: Option<u64>,
    ceiling: u64,
    identity: Option<grapt_types::RequestContextIdentity>,
    rows: Vec<(u64, CodexInputItem)>,
    response_order: response_order::ResponseOrder,
    efforts: std::collections::BTreeMap<u64, grapt_provider::ReasoningEffort>,
    summary: Option<String>,
    original_users: bool,
    /// A provider compaction's items, standing where `summary` would.
    provider: Vec<CodexInputItem>,
    /// Original user messages and deterministic tool facts before the cut.
    prefix: Vec<CodexInputItem>,
}

pub(super) struct StructuralAdmission {
    pub seq: grapt_types::EventSeq,
    pub observed: u64,
    pub limit: u64,
}

const SUMMARY_LABEL: &str = "[Model-written continuation summary. The current user input and retained exact history are authoritative. Omitted tool output is recoverable with the history tool.]\n";

fn labelled_summary(summary: &str) -> String {
    format!("{SUMMARY_LABEL}{summary}")
}

impl RequestContext {
    #[cfg(test)]
    fn into_input(self) -> Vec<CodexInputItem> {
        self.into_positioned_input()
            .into_iter()
            .map(|(_, item)| item)
            .collect()
    }

    fn into_positioned_input(self) -> Vec<(Option<u64>, CodexInputItem)> {
        let mut input: Vec<_> = self.prefix.into_iter().map(|item| (None, item)).collect();
        if let Some(summary) = self.summary {
            input.push((
                None,
                CodexInputItem::Message(InputMessage {
                    role: MessageRole::Assistant,
                    content: retained_users::labelled_summary(&summary, self.original_users),
                }),
            ));
        }
        input.extend(self.provider.into_iter().map(|item| (None, item)));
        let mut items = self
            .response_order
            .emit_positioned(self.rows, &self.efforts)
            .into_iter()
            .peekable();
        let mut started = false;
        while let Some((seq, item)) = items.next() {
            // A forked child's turn starts before its prompt's effort update:
            // the update belongs to that turn, never to the inherited prefix.
            if !started && self.child_input == Some(seq) {
                let opens = match &item {
                    CodexInputItem::EffortUpdate(_) => items
                        .peek()
                        .is_some_and(|(next, next_item)| *next == seq && user_input(next_item)),
                    other => user_input(other),
                };
                if opens {
                    input.push((None, CodexInputItem::UserTurnStart));
                    started = true;
                }
            }
            input.push((Some(seq), item));
        }
        input
    }
}

fn user_input(item: &CodexInputItem) -> bool {
    matches!(item, CodexInputItem::Message(message) if message.role == MessageRole::User)
        || matches!(item, CodexInputItem::ImageUser { .. })
}

impl DurableContinuation {
    pub(super) fn new(
        gateway: InboxGateway,
        artifacts: Arc<FilesystemArtifactStore>,
        session: SessionId,
        input: MessageId,
    ) -> Self {
        Self {
            snapshots: gateway.snapshot_source(),
            gateway: Arc::new(gateway),
            artifacts,
            session,
            input,
            redeemer: Arc::default(),
            compatible_reasoning: Arc::new(Mutex::new(Default::default())),
            recovery: None,
            coverage: None,
            background: None,
            summary_floor: None,
        }
    }

    /// The gateway fixtures seed and read the inbox through.
    #[cfg(test)]
    fn test_gateway(&self) -> &InboxGateway {
        &self.gateway
    }

    pub(super) fn with_background_recovery(mut self, notice: Option<String>) -> Self {
        self.background = notice;
        self
    }

    pub(super) fn with_compaction_recovery(
        mut self,
        registry: compaction_recovery::Registry,
    ) -> Self {
        self.recovery = Some(compaction_recovery::Session::new(
            registry,
            self.session.clone(),
            self.input.clone(),
        ));
        self
    }

    /// Read the promoted input before replacing this chain's context coordinate.
    pub(super) fn promote_input(
        &mut self,
        input: &MessageId,
    ) -> Result<String, grapt_runtime::InputContextError> {
        let session = self.session.clone();
        let promoted_input = input.clone();
        let promoted = crate::application::read_projection::blocking(|| {
            self.gateway
                .exclusive_blocking(move |inbox| inbox.promoted_input(&session, &promoted_input))
        })??;
        self.input = input.clone();
        if let Some(recovery) = &mut self.recovery {
            recovery.promote_input(input);
        }
        Ok(promoted.text)
    }

    pub(crate) fn trim_requested(&self) -> bool {
        self.recovery
            .as_ref()
            .is_some_and(|recovery| recovery.trim_requested())
    }

    /// The same continuation, sharing its selected target, for the compactor.
    pub(super) fn share(&self) -> Self {
        Self {
            snapshots: self.snapshots.clone(),
            gateway: self.gateway.clone(),
            artifacts: Arc::clone(&self.artifacts),
            session: self.session.clone(),
            input: self.input.clone(),
            redeemer: Arc::clone(&self.redeemer),
            compatible_reasoning: Arc::clone(&self.compatible_reasoning),
            recovery: self.recovery.clone(),
            coverage: self.coverage.clone(),
            background: self.background.clone(),
            summary_floor: self.summary_floor,
        }
    }

    /// Whether every provider compaction item may go to the selected target.
    /// Without a selection (tests and readers that only need coordinates) the
    /// items stand.
    fn redeems(&self, items: &[grapt_provider::ProviderReplay]) -> bool {
        lock(&self.redeemer)
            .as_ref()
            .is_none_or(|target| items.iter().all(|item| item.redeemable_for(target)))
    }

    #[cfg(test)]
    pub(super) fn request_input(
        &self,
        prompt: &str,
        continuation_required: bool,
    ) -> Result<Vec<CodexInputItem>, String> {
        let input = self
            .request_context(prompt, continuation_required, None, true)?
            .into_input();
        Ok(input)
    }

    pub(crate) fn operation_mail(
        &self,
        step: grapt_types::StepNumber,
    ) -> Result<
        Option<grapt_session::inbox::operation_mail::OperationMailBatch>,
        crate::stateengine::agent_mail::AgentMailError,
    > {
        crate::stateengine::agent_mail::prepare(&self.gateway, &self.session, step)
    }

    #[cfg(test)]
    pub(super) fn request_with_identity(
        &self,
        prompt: &str,
        continuation_required: bool,
    ) -> Result<
        (
            Vec<CodexInputItem>,
            Option<grapt_types::RequestContextIdentity>,
        ),
        String,
    > {
        self.request_with_instructions(prompt, continuation_required, &[])
            .map(|(input, identity, _)| (input, identity))
            .map_err(String::from)
    }
}

// A context that exceeds these bounds is refused, never silently shortened.
const MAX_CONTEXT_ITEMS: usize = 4 * MAX_CONTINUATION_ROWS;

/// Whether retained rows, the facts item and the summary's own items (one
/// for a text summary, each committed item for a provider compaction) exceed
/// the request's item bound.
fn exceeds_item_bound(
    rows: usize,
    prefix_items: usize,
    summary: Option<&str>,
    provider: &[CodexInputItem],
) -> bool {
    let summary_items = if summary.is_some() { 1 } else { provider.len() };
    rows.saturating_add(prefix_items)
        .saturating_add(summary_items)
        > MAX_CONTEXT_ITEMS
}
/// Public path label; the stored summary stays unchanged for model replay.
pub(crate) fn se_summary_notice(text: &str) -> String {
    format!("[Compacted with Grapt summary.]\n{text}")
}

/// The public fact, item count and usage of a committed provider compaction.
pub(crate) fn provider_compaction_notice(
    artifacts: &FilesystemArtifactStore,
    descriptor: &grapt_types::CompactionDescriptor,
) -> Result<String, ProviderCompactionNoticeError> {
    let grapt_types::RetainedHistory::DeterministicSelection {
        descriptor: selection,
    } = descriptor.retained()
    else {
        return Err(ProviderCompactionNoticeError::MissingSelection);
    };
    if selection.length() > retained::MAX_SELECTION_BYTES {
        return Err(ProviderCompactionNoticeError::SelectionTooLarge);
    }
    let text = read_artifact_text(
        artifacts,
        selection,
        CaptureDisposition::Complete,
        "selection",
    )?;
    match retained::Selection::decode(text.as_str())?.server {
        Some(retained::ServerOutcome::Committed {
            items,
            input_tokens,
            output_tokens,
            ..
        }) => Ok(compaction::provider_notice(
            items,
            (input_tokens, output_tokens),
        )),
        Some(retained::ServerOutcome::Fallback { .. }) | None => {
            Err(ProviderCompactionNoticeError::MissingCommittedRecord)
        }
    }
}

pub(super) const MAX_CONTEXT_BYTES: usize = 4 * 1024 * 1024;
fn context_item_bytes(item: &CodexInputItem) -> usize {
    match item {
        CodexInputItem::EffortUpdate(value) => value.as_str().len(),
        CodexInputItem::Message(message) => message.content.len(),
        CodexInputItem::ImageUser {
            text: output,
            images,
        }
        | CodexInputItem::ImageToolOutput { output, images, .. } => {
            output.as_str().len().saturating_add(images.byte_len())
        }
        CodexInputItem::CompatibleReasoning(text) => text.as_str().len(),
        CodexInputItem::ProviderReplay(replay) => replay.byte_len(),
        CodexInputItem::ToolCall { arguments, .. }
        | CodexInputItem::TextToolCall {
            input: arguments, ..
        } => arguments.as_str().len(),
        CodexInputItem::ToolOutput { output, .. } => output.as_str().len(),
        CodexInputItem::AssistantResponseStart
        | CodexInputItem::UserTurnStart
        | CodexInputItem::CompactionTrigger => 0,
    }
}

fn push_context(
    rows: &mut Vec<(u64, CodexInputItem)>,
    bytes: &mut usize,
    seq: u64,
    item: CodexInputItem,
) -> Result<(), ContextError> {
    let length = context_item_bytes(&item);
    let next = bytes
        .checked_add(length)
        .ok_or("conversation byte count overflowed")?;
    if next > MAX_CONTEXT_BYTES {
        return Err(ContextError::over_bytes(Bound::Conversation, next));
    }
    if rows.len() >= MAX_CONTEXT_ITEMS {
        return Err(ContextError::over_items(
            Bound::Conversation,
            rows.len().saturating_add(1),
        ));
    }
    *bytes = next;
    rows.push((seq, item));
    Ok(())
}

fn permission_calls(
    store: &EventStore,
    session: &SessionId,
    from: Option<grapt_types::EventSeq>,
    until: Option<grapt_types::EventSeq>,
) -> Result<Vec<PermissionCall>, history_tool::ToolHistoryError> {
    let reused = history_tool::ReusedCalls::read(store, session)?;
    permission_calls_for(
        store,
        session,
        (from, until),
        None,
        MAX_CONTINUATION_ROWS,
        &reused,
    )
}

/// `target` is a recorded id; each ask is labelled with the call it belongs to.
fn permission_calls_for(
    store: &EventStore,
    session: &SessionId,
    (from, until): (Option<grapt_types::EventSeq>, Option<grapt_types::EventSeq>),
    target: Option<&ToolCallId>,
    max_rows: usize,
    reused: &history_tool::ReusedCalls,
) -> Result<Vec<PermissionCall>, history_tool::ToolHistoryError> {
    let rows = scoped_rows(
        store,
        session,
        "permission.asked.2",
        from,
        until,
        Scope::Call(target, "$.source.callID"),
        max_rows,
    )?;
    history_tool::decode_permission_calls(rows, reused)
}

/// The tool a recorded permission was asked for.
///
/// The built-in actions are their own vocabulary and keep their mappings. An
/// MCP tool's durable action IS its published qualified name, so it is carried
/// through and VALIDATED rather than matched against a list.
///
/// Refusing every non-built-in meant a Session could not be replanned after an
/// approved MCP call: the tool ran, returned its result, and the next Step's
/// plan was refused because this reconstruction did not recognise the name.
///
/// THE RECORDED NAME IS THE AUTHORITY, not today's MCP catalog. Replaying a
/// completed exchange is reading history, not authorising a call, so a server
/// that has since disappeared or been reconfigured must not change what this
/// history says happened. Nothing here consults the registry.
fn tool_name(action: &str, call: &ToolCallId) -> Result<ToolName, history_tool::ToolHistoryError> {
    let name = match action {
        "read" => READ_TOOL,
        "write" | "fs.modify" => EDIT_TOOL,
        "fs.create" | "fs.overwrite" => WRITE_TOOL,
        "shell" => SHELL_TOOL,
        recorded => recorded,
    };
    ToolName::new(name).ok_or_else(|| history_tool::ToolHistoryError::InvalidAction {
        call: call.clone(),
        action: action.to_owned(),
    })
}

fn tool_source(
    value: &serde_json::Value,
) -> Result<Option<(MessageId, ToolCallId)>, history_tool::ToolHistoryError> {
    let object = value
        .as_object()
        .ok_or(history_tool::ToolHistoryError::SourceNotObject)?;
    let kind = object
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or(history_tool::ToolHistoryError::MissingSourceType)?;
    if kind != "tool" {
        return Ok(None);
    }
    if object.len() != 3 {
        return Err(history_tool::ToolHistoryError::InvalidSourceFields);
    }
    let message = object
        .get("messageID")
        .and_then(serde_json::Value::as_str)
        .ok_or(history_tool::ToolHistoryError::MissingSourceMessage)?
        .parse::<MessageId>()
        .map_err(history_tool::ToolHistoryError::InvalidSourceMessage)?;
    let call = ToolCallId::new(
        object
            .get("callID")
            .and_then(serde_json::Value::as_str)
            .ok_or(history_tool::ToolHistoryError::MissingSourceCall)?,
    )
    .ok_or(history_tool::ToolHistoryError::InvalidSourceCall)?;
    Ok(Some((message, call)))
}

#[derive(Debug)]
struct ToolIdentity {
    seq: u64,
    message: MessageId,
    call: ToolCallId,
    tool: ToolName,
    execution: grapt_types::ToolExecution,
    explicit_execution: bool,
}

/// `target` is a recorded id; each identity is labelled with its own call.
fn tool_identities(
    store: &EventStore,
    session: &SessionId,
    (from, until): (Option<grapt_types::EventSeq>, Option<grapt_types::EventSeq>),
    target: Option<&ToolCallId>,
    max_rows: usize,
    reused: &history_tool::ReusedCalls,
) -> Result<Vec<ToolIdentity>, history_tool::ToolHistoryError> {
    let mut identities = Vec::new();
    for (version, kind) in [
        (1, "session.tool.input.started.1"),
        (2, "session.tool.input.started.2"),
    ] {
        let rows = scoped_rows(
            store,
            session,
            kind,
            from,
            until,
            Scope::Call(target, "$.callID"),
            max_rows,
        )?;
        let decoded = history_tool::decode_tool_identities(session, rows, version, reused)?;
        identities = history_tool::merge_identities(identities, decoded, max_rows)?;
    }
    Ok(identities)
}

/// The explicit bounds one bounded history read admits: the sequence range
/// and the row ceiling of that read.
#[derive(Clone, Copy)]
struct BoundedWindow {
    from: Option<grapt_types::EventSeq>,
    until: Option<grapt_types::EventSeq>,
    max_rows: usize,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// How one projection carrier records a reader-pool failure. Every carrier
/// states it: exhausted reader capacity is a wait where the carrier has one,
/// never a detail string that later reads as a terminal refusal.
pub(crate) trait ReadFailure {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self;
}

fn planning_read_failure<E: From<String>>(
    error: grapt_store::gateway::GatewayError,
    capacity_busy: impl FnOnce() -> E,
) -> E {
    use grapt_store::gateway::GatewayError;
    match error {
        GatewayError::Busy | GatewayError::StorageStalled => capacity_busy(),
        GatewayError::Closed
        | GatewayError::WriterReentry
        | GatewayError::Panicked
        | GatewayError::ExclusivePanicked
        | GatewayError::LeftOpen
        | GatewayError::OutcomeUnknown
        | GatewayError::Storage(_)
        | GatewayError::SqliteStorage(_)
        | GatewayError::WriterStopped(_)
        | GatewayError::Close(_)
        | GatewayError::Read(_)
        | GatewayError::Start(_) => E::from(error.to_string()),
    }
}

impl ReadFailure for grapt_runtime::PlanRefusal {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        planning_read_failure(error, Self::capacity_busy)
    }
}

impl ReadFailure for grapt_runtime::provider_source::ContextAdmissionRefusal {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        planning_read_failure(error, || Self::CapacityBusy)
    }
}

#[cfg(test)]
impl ReadFailure for String {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        error.to_string()
    }
}

impl ReadFailure for ContextError {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        Self::GatewayFailed(error)
    }
}

impl DurableContinuation {
    /// The projection may run on the writer for a memory store, so it owns
    /// a shared copy of this continuation.
    pub(crate) fn read_projection<T, E>(
        &self,
        project: impl FnOnce(&ContinuationRead<'_, '_>) -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: ReadFailure + Send + 'static,
    {
        let continuation = self.share();
        crate::application::read_projection::blocking(|| {
            self.snapshots
                .as_ref()
                .map_err(Clone::clone)?
                .project(move |inbox| {
                    project(&ContinuationRead {
                        continuation: &continuation,
                        inbox,
                    })
                })
        })
        .map_err(E::read_failed)?
    }

    /// Retain typed capacity refusals for one finite planning projection.
    pub(crate) fn read_for_plan<T: Send + 'static>(
        &self,
        project: impl FnOnce(&ContinuationRead<'_, '_>) -> Result<T, grapt_runtime::PlanRefusal>
            + Send
            + 'static,
    ) -> Result<T, grapt_runtime::PlanRefusal> {
        self.read_projection(project)
    }

    /// Context admission is read-only and shares one finite snapshot.
    pub(crate) fn read_for_context_admission<T: Send + 'static>(
        &self,
        project: impl FnOnce(&ContinuationRead<'_, '_>) -> Result<T, grapt_types::ContextFailure>
            + Send
            + 'static,
    ) -> Result<T, grapt_runtime::provider_source::ContextAdmissionRefusal> {
        use grapt_runtime::provider_source::ContextAdmissionRefusal;
        self.read_projection(move |reader| project(reader).map_err(ContextAdmissionRefusal::from))
    }
}

impl DurableContinuation {
    pub(crate) fn request_with_instructions(
        &self,
        prompt: &str,
        continuation_required: bool,
        updates: &[grapt_session::instruction::InstructionUpdate],
    ) -> Result<
        (
            Vec<CodexInputItem>,
            Option<grapt_types::RequestContextIdentity>,
            usize,
        ),
        ContextError,
    > {
        let (prompt, updates) = (prompt.to_owned(), updates.to_vec());
        self.read_projection(move |reader| {
            reader.request_with_instructions(&prompt, continuation_required, &updates)
        })
    }
}

impl ContinuationRead<'_, '_> {
    pub(crate) fn request_with_instructions(
        &self,
        prompt: &str,
        continuation_required: bool,
        updates: &[grapt_session::instruction::InstructionUpdate],
    ) -> Result<
        (
            Vec<CodexInputItem>,
            Option<grapt_types::RequestContextIdentity>,
            usize,
        ),
        ContextError,
    > {
        let mut context = self.request_context(prompt, continuation_required, None, true)?;
        let mut bytes = context
            .rows
            .iter()
            .map(|(_, item)| context_item_bytes(item))
            .sum::<usize>()
            .saturating_add(
                context
                    .efforts
                    .values()
                    .map(|value| value.as_str().len())
                    .sum::<usize>(),
            )
            .saturating_add(context.prefix.iter().map(context_item_bytes).sum::<usize>())
            .saturating_add(context.summary.as_deref().map_or(0, |summary| {
                retained_users::labelled_summary(summary, context.original_users).len()
            }))
            .saturating_add(
                context
                    .provider
                    .iter()
                    .map(context_item_bytes)
                    .sum::<usize>(),
            );
        for update in updates
            .iter()
            .filter(|update| update.seq.value() < context.ceiling)
        {
            push_context(
                &mut context.rows,
                &mut bytes,
                update.seq.value(),
                crate::instructions::epoch_update(update),
            )?;
        }
        // Unknown effects no output shows (nested, or before the retained cut)
        // still warn the model; see `unknown_effects`.
        let shown = context.rows.iter().map(|(seq, _)| *seq).collect();
        let notices = unknown_effects::notices(
            self.inbox.store(),
            &self.continuation.session,
            context.ceiling,
            &shown,
        )?;
        for (seq, notice) in notices {
            push_context(&mut context.rows, &mut bytes, seq, notice)?;
        }
        let background = self.continuation.background.as_ref().map(|notice| {
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: notice.clone(),
            })
        });
        if let Some(item) = &background {
            bytes = bytes.saturating_add(context_item_bytes(item));
            if bytes > MAX_CONTEXT_BYTES {
                return Err(ContextError::over_bytes(Bound::Conversation, bytes));
            }
        }
        let items = context.rows.len()
            + context.response_order.boundaries()
            + context.efforts.len()
            + usize::from(context.child_input.is_some())
            + usize::from(background.is_some());
        if exceeds_item_bound(
            items,
            context.prefix.len(),
            context.summary.as_deref(),
            &context.provider,
        ) {
            return Err(ContextError::over_items(
                Bound::Conversation,
                context_error::retained_items(
                    items,
                    context.prefix.len(),
                    context.summary.as_deref(),
                    &context.provider,
                ),
            ));
        }
        context.rows.sort_by_key(|(seq, _)| *seq);
        if context.rows.windows(2).any(|rows| rows[0].0 == rows[1].0) {
            return Err("instruction update repeats a conversation position".into());
        }
        let identity = context.identity.clone();
        let current = context.current_input;
        let positioned = context.into_positioned_input();
        let protected_from = positioned
            .iter()
            .position(|(seq, _)| *seq == Some(current))
            .ok_or("current input has no projected durable position")?;
        let turn_end = protected_from
            + 1
            + usize::from(matches!(
                positioned.get(protected_from),
                Some((_, CodexInputItem::EffortUpdate(_)))
            ));
        let mut input: Vec<_> = positioned.into_iter().map(|(_, item)| item).collect();
        input.splice(turn_end..turn_end, background);
        Ok((input, identity, protected_from))
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ProviderCompactionNoticeError {
    #[error("provider compaction has no deterministic selection")]
    MissingSelection,
    #[error("provider compaction selection exceeds its bound")]
    SelectionTooLarge,
    #[error("provider compaction has no committed record")]
    MissingCommittedRecord,
    #[error("{0}")]
    ArtifactUnreadable(#[from] artifact_reads::ArtifactReadError),
    #[error("{0}")]
    InvalidSelection(#[from] retained::SelectionDecodeError),
}
