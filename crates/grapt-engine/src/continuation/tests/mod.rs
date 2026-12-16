use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use grapt_provider::{
    AdapterState, AttemptFragment, CodexInputItem, CodexToolText, FinishReason, InputMessage,
    MessageRole, ToolExecution, ToolName, MAX_CODEX_TOOL_TEXT_BYTES,
};
use grapt_runtime::{
    AttemptOwner, DurableAttemptOwner, DurableFact, NoLiveSubscribers, MAX_BLOCK_CAPTURE_BYTES,
};
use grapt_session::inbox::{
    AdmitRequest, ExposedStore, Inbox, InboxGateway, InboxGatewayOwner, LentInbox, PromoteScope,
};
use grapt_session::SessionHistoryStore;
use grapt_store::artifact::{
    ArtifactKind, ArtifactStore, CaptureBound, FilesystemArtifactStore, Sensitivity,
};
use grapt_store::event::session_tool_terminal::StoredTerminal;
use grapt_store::session_event_queries::{scoped_rows, Scope};
use grapt_store::write::EventStore;
use grapt_store::AggregateId;
use grapt_types::{
    AccountId, AgentId, BaseModelId, CaptureDisposition, ClockAuthority, CompactionDescriptor,
    CompactionDescriptorParts, CompactionId, CompactionSummary, CompactionTrigger, ContextEpoch,
    ContextWindowId, CredentialVersion, DeliveryMode, EventId, EventSeq, IdAuthority, IdToken,
    MessageId, ModelCatalog, ModelCatalogRecord, ModelCatalogVersion, ModelFamilyId, ModelId,
    ModelRegistry, ModelRouteId, NextRequestRef, PhysicalAttemptId, PolicyVersion, ProjectId,
    ProviderId, RequestContextIdentity, ResolvedModelTarget, RetainedHistory,
    RetentionPolicyVersion, RoutingRequest, SessionId, StepNumber, Timestamp, ToolCallId,
    ToolTerminalArtifact, ToolTerminalOutcome,
};

use super::admission;
use super::artifact_reads::read_text as read_artifact_text;
use super::context_error::ContextError;
use super::recent::{self, RecentPreparationError, WindowError, WindowToolRows};
use super::recovery_reference::{RecoveryAnchor, RecoveryReferenceError};
use super::request_context::{
    self, DurableToolHistory, PermissionCall, RequestContext, RequestContextConfig,
    RequestContextHost, MAX_REASONING_REPLAY_BYTES,
};
use super::retained::{Selection, MAX_SUMMARY_BYTES, RETENTION_POLICY};
use super::retained_facts::ToolCallLookup;
use super::retained_users::SUMMARY_LABEL;
use super::reused::{model_terminals, ReusedCalls};
use super::rows::{
    context_item_bytes, BoundedWindow, StoredCall, StoredOutput, MAX_CONTEXT_BYTES,
    MAX_CONTEXT_ITEMS, MAX_CONTINUATION_ROWS,
};
use super::structural::{self, StructuralAdmission, StructuralReadError};
use super::summarization::{self, SummarizationHost};
use super::tool_outputs::{self, ToolOutputFormatHost};
use super::user_input::UserImageReplay;
use crate::response_order;
use crate::{CallRow, ListMetadata, Outcome, Source};

const READ_TOOL: &str = "read";
const UNREADABLE_OUTCOME: &str =
    "The recorded tool output is unavailable because its stored outcome row is unreadable.";

static FIXTURE_ORDINAL: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
struct FixedClock;

impl ClockAuthority for FixedClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(1_788_220_800_000)
    }
}

#[derive(Debug, Default)]
struct CountingIds(AtomicU64);

impl IdAuthority for CountingIds {
    fn mint(&self) -> IdToken {
        let value = self.0.fetch_add(1, Ordering::SeqCst);
        IdToken::new(format!("d2a{value:012x}"))
            .unwrap_or_else(|| panic!("the deterministic identity is non-empty"))
    }
}

#[derive(Debug)]
struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Result<Self, String> {
        let ordinal = FIXTURE_ORDINAL.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "grapt-engine-cont-{}-{label}-{ordinal}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        Ok(Self(root))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_artifacts(root: &Path) -> Result<FilesystemArtifactStore, String> {
    FilesystemArtifactStore::open(
        root,
        b"d2a-continuation-test-key".to_vec(),
        Box::new(FixedClock),
    )
    .map_err(|error| error.to_string())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(error) => panic!("test continuation lock poisoned: {error}"),
    }
}

struct FixtureGateway {
    _owner: InboxGatewayOwner,
    gateway: InboxGateway,
}

impl FixtureGateway {
    fn start(store: EventStore) -> Result<Self, String> {
        let owner = InboxGatewayOwner::start(store, grapt_store::gateway::GatewayConfig::default())
            .map_err(|error| error.to_string())?;
        let gateway = owner.handle();
        Ok(Self {
            _owner: owner,
            gateway,
        })
    }
}

fn on_test_writer<R: Send + 'static>(
    gateway: &InboxGateway,
    work: impl FnOnce(&mut LentInbox<'_>) -> R + Send + 'static,
) -> Result<R, String> {
    gateway
        .exclusive_blocking(work)
        .map_err(|error| error.to_string())
}

fn promote_test_input(
    gateway: &InboxGateway,
    session: &SessionId,
    input: &MessageId,
    text: &str,
) -> Result<(), String> {
    let admitted: EventId = format!("evt_admit_{}", input.as_str())
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    let promoted: EventId = format!("evt_promote_{}", input.as_str())
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    let (session, input, text) = (session.clone(), input.clone(), text.to_owned());
    on_test_writer(gateway, move |inbox| {
        inbox
            .admit(AdmitRequest {
                event_id: &admitted,
                session: &session,
                input: &input,
                text: &text,
                delivery: DeliveryMode::Queue,
                resume: true,
                created_ms: 1234,
            })
            .map_err(|error| error.to_string())?;
        let result = inbox
            .promote_next(
                &session,
                PromoteScope::InputAtIdle,
                &mut || promoted.clone(),
                1234,
            )
            .map_err(|error| error.to_string())?;
        if result.is_none() {
            return Err("fixture input was not promoted".to_owned());
        }
        Ok(())
    })?
}

struct EngineToolOutputHost;

impl ToolOutputFormatHost for EngineToolOutputHost {
    fn is_previewed_tool(&self, _: &str) -> bool {
        false
    }
    fn project_preview(
        &self,
        _: &str,
        _: &ToolCallId,
        text: &str,
    ) -> Result<CodexToolText, Box<dyn std::error::Error + Send + Sync + 'static>> {
        CodexToolText::try_new(text.to_owned()).map_err(|error| Box::new(error) as _)
    }
    fn image_tool_name(&self) -> &str {
        "view_image"
    }
    fn has_image_receipt(&self, _: &str) -> bool {
        false
    }
    fn replay_image_description(
        &self,
        _: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync + 'static>> {
        Err(Box::new(std::io::Error::other("image replay unavailable")))
    }
    fn codemode_owns(&self, _: &str, _: ToolExecution, _: Option<&str>) -> bool {
        false
    }
    fn codemode_public_cause(&self, _: grapt_types::ToolFailureReason, _: &str) -> Option<String> {
        None
    }
    fn public_missing_skill_detail(&self, _: &str) -> Option<String> {
        None
    }
    fn native_failure_max_bytes(&self) -> usize {
        512
    }
    fn native_failure_public_detail(&self, _: &str, _: Option<&str>, _: &str) -> Option<String> {
        None
    }
    fn format_failure_text(&self, text: &str) -> String {
        text.to_owned()
    }
    fn report_diagnostic(&self, _: String) {}
}

struct ToolIdentity {
    seq: u64,
    message: MessageId,
    call: ToolCallId,
    tool: ToolName,
    execution: ToolExecution,
}

fn tool_err(msg: impl Into<String>) -> WindowError {
    WindowError::Tool(Box::new(std::io::Error::other(msg.into())))
}

fn read_identities(
    store: &EventStore,
    session: &SessionId,
    (from, until): (Option<EventSeq>, Option<EventSeq>),
    target: Option<&ToolCallId>,
    max_rows: usize,
    reused: &ReusedCalls,
) -> Result<Vec<ToolIdentity>, WindowError> {
    let mut all = Vec::new();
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
        )
        .map_err(|e| tool_err(e.to_string()))?;
        for (seq, raw) in rows {
            let value: serde_json::Value =
                serde_json::from_str(&raw).map_err(|e| tool_err(e.to_string()))?;
            let data = grapt_store::event::session_tool_identity::decode(version, &value)
                .map_err(|e| tool_err(e.to_string()))?;
            if data.session != *session {
                return Err(tool_err("foreign tool identity"));
            }
            let call = reused.label(&data.call, seq);
            if all.iter().any(|held: &ToolIdentity| held.call == call) {
                return Err(tool_err("duplicate tool identity"));
            }
            all.push(ToolIdentity {
                seq,
                message: data.message,
                call,
                tool: ToolName::new(data.tool.as_str())
                    .ok_or_else(|| tool_err("invalid tool name"))?,
                execution: data.execution,
            });
        }
    }
    if all.len() > max_rows {
        return Err(tool_err("tool identity row bound exceeded"));
    }
    Ok(all)
}

fn stored_calls_for(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    window: BoundedWindow,
    target: Option<&ToolCallId>,
    mut budget: Option<&mut usize>,
) -> Result<Vec<StoredCall>, WindowError> {
    let reused = ReusedCalls::read(store, session).map_err(|e| tool_err(e.to_string()))?;
    let shown = target;
    let recorded = target.map(|t| reused.recorded(t));
    let target = recorded.as_ref();
    let history = SessionHistoryStore::over(store);
    let page = match (target, window.from, window.until) {
        (Some(target), _, _) => history.tool_call_page_for(session, target),
        (None, Some(from), Some(until))
            if window.max_rows == grapt_session::MAX_TOOL_CALL_PAGE_ROWS =>
        {
            history.tool_call_page_window_from(session, from, until)
        }
        (None, Some(from), Some(until)) => history.tool_call_page_window_from_bounded(
            session,
            from,
            until,
            window.max_rows,
            MAX_CONTEXT_BYTES,
        ),
        (None, Some(from), None) => history.tool_call_page_from(session, from),
        (None, None, Some(until)) => history.tool_call_page_window(session, until),
        (None, None, None) => history.tool_call_page(session),
    }
    .map_err(|source| WindowError::History {
        prefix: "tool continuation history is unreadable",
        source,
    })?;
    let identities = read_identities(
        store,
        session,
        (window.from, window.until),
        target,
        window.max_rows,
        &reused,
    )?;
    let by_call: HashMap<&ToolCallId, &ToolIdentity> =
        identities.iter().map(|i| (&i.call, i)).collect();
    let mut seen = HashSet::new();
    let mut calls = Vec::with_capacity(page.rows().len());
    for row in page.rows() {
        let call = reused.label(row.call(), row.committed().seq);
        if !seen.insert(call.clone()) {
            return Err(tool_err(format!("duplicate call {call}")));
        }
        let identity = by_call.get(&call).copied();
        if identity.is_some_and(|h| h.message != *row.message() || h.seq >= row.committed().seq) {
            return Err(tool_err("tool identity out of order"));
        }
        let tool = identity.map(|h| h.tool.clone());
        if let Some(budget) = budget.as_mut() {
            let charge = recent::TOOL_CALL_LABEL
                .len()
                .checked_add(tool.as_ref().map_or(0, |n| n.as_str().len()))
                .and_then(|v| v.checked_add(1))
                .and_then(|v| v.checked_add(row.payload().length() as usize))
                .and_then(|v| v.checked_add(1))
                .ok_or("recent tool calls overflow the request context bound")?;
            recent::charge_recent(
                budget,
                charge,
                "recent tool calls exceed the request context bound",
            )?;
        }
        let arguments = read_artifact_text(
            artifacts,
            row.payload(),
            row.disposition(),
            "tool arguments",
        )?;
        calls.push(StoredCall {
            seq: row.committed().seq,
            message: row.message().clone(),
            call,
            tool,
            permission_tool: None,
            arguments,
            execution: identity.map_or(ToolExecution::Local, |i| i.execution),
            image_read: None,
        });
    }
    if let Some(shown) = shown {
        calls.retain(|c| c.call == *shown);
    }
    Ok(calls)
}

fn stored_outputs_for(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    window: BoundedWindow,
    target: Option<&ToolCallId>,
    budget: Option<(&mut usize, &[StoredCall])>,
) -> Result<Vec<StoredOutput>, WindowError> {
    let rows = model_terminals(
        store,
        session,
        (window.from, window.until),
        target,
        window.max_rows,
    )
    .map_err(|e| tool_err(e.to_string()))?;
    let context_calls = if target.is_none() && budget.is_none() {
        Some(stored_calls_for(
            store, session, artifacts, window, None, None,
        )?)
    } else {
        None
    };
    let rows = rows.into_iter().map(|r| (r.seq, r.terminal)).collect();
    tool_outputs::assemble_outputs(
        &EngineToolOutputHost,
        rows,
        artifacts,
        budget,
        context_calls.as_deref(),
        false,
    )
}

struct EngineToolRows;

impl ToolCallLookup for EngineToolRows {
    fn call_in_window(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        window: BoundedWindow,
        call: &ToolCallId,
    ) -> Result<Option<StoredCall>, WindowError> {
        Ok(
            stored_calls_for(store, session, artifacts, window, Some(call), None)?
                .into_iter()
                .next(),
        )
    }
}

impl WindowToolRows for EngineToolRows {
    fn calls(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        window: BoundedWindow,
        budget: &mut usize,
    ) -> Result<Vec<StoredCall>, WindowError> {
        stored_calls_for(store, session, artifacts, window, None, Some(budget))
    }

    fn outputs(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        window: BoundedWindow,
        budget: (&mut usize, &[StoredCall]),
    ) -> Result<Vec<StoredOutput>, WindowError> {
        stored_outputs_for(store, session, artifacts, window, None, Some(budget))
    }
}

struct EngineContinuationHost;

impl UserImageReplay for EngineContinuationHost {
    fn replay_user_image(
        &self,
        _: &str,
    ) -> Result<grapt_provider::InputImages, Box<dyn std::error::Error + Send + Sync + 'static>>
    {
        Err(Box::new(std::io::Error::other(
            "user image replay unavailable",
        )))
    }
}

impl RequestContextHost for EngineContinuationHost {
    fn tool_call_lookup(&self) -> &dyn ToolCallLookup {
        &EngineToolRows
    }
    fn require_resolved_effects(&self, _: &EventStore, _: &SessionId) -> Result<(), ContextError> {
        Ok(())
    }
    fn child_parent_session(
        &self,
        _: &EventStore,
        _: &SessionId,
    ) -> Result<Option<SessionId>, ContextError> {
        Ok(None)
    }
    fn unpreviewed_builtin_tools(&self) -> Vec<&'static str> {
        vec![
            "read",
            "edit",
            "write",
            "apply_patch",
            "glob",
            "grep",
            "ls",
            "list",
        ]
    }
    fn preview_budget<'a>(
        &self,
        _: &'a [&'static str],
    ) -> Option<grapt_store::session_event_queries::boundary::PreviewBudget<'a>> {
        None
    }
    fn durable_tool_rows(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        from: Option<EventSeq>,
        until: Option<EventSeq>,
    ) -> Result<DurableToolHistory, ContextError> {
        let window = BoundedWindow {
            from,
            until,
            max_rows: MAX_CONTINUATION_ROWS,
        };
        let calls = stored_calls_for(store, session, artifacts, window, None, None)
            .map_err(|e| ContextError::ToolHistoryUnreadable(Box::new(e)))?;
        let rows = model_terminals(store, session, (from, until), None, MAX_CONTINUATION_ROWS)
            .map_err(|e| ContextError::ToolHistoryUnreadable(Box::new(e)))?
            .into_iter()
            .map(|r| (r.seq, r.terminal))
            .collect();
        let outputs = tool_outputs::assemble_outputs(
            &EngineToolOutputHost,
            rows,
            artifacts,
            None,
            Some(&calls),
            true,
        )
        .map_err(|e| ContextError::ToolHistoryUnreadable(Box::new(e)))?;
        Ok(DurableToolHistory {
            permissions: Vec::<PermissionCall>::new(),
            calls,
            outputs,
        })
    }
    fn context_call(
        &self,
        call: ToolCallId,
        tool: ToolName,
        arguments: CodexToolText,
        _: Option<&str>,
    ) -> Result<CodexInputItem, ContextError> {
        Ok(CodexInputItem::ToolCall {
            call,
            tool,
            arguments,
        })
    }
    fn provider_output(
        &self,
        _: &ToolName,
        _: Option<&PermissionCall>,
        _: &StoredCall,
        output: &StoredOutput,
    ) -> Result<CodexInputItem, ContextError> {
        Ok(CodexInputItem::ToolOutput {
            call: output.call.clone(),
            output: output.output.clone(),
            is_error: output.error.is_some(),
        })
    }
    fn recovery_anchor<S: ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        session: &SessionId,
        before: EventSeq,
    ) -> Result<RecoveryAnchor, RecoveryReferenceError> {
        let event = grapt_store::session_event_queries::bounds::visible_head_before(
            inbox.store(),
            session,
            before,
        )
        .map_err(|e| RecoveryReferenceError::UnreadableAnchor(Box::new(e)))?
        .map(EventSeq::value);
        Ok(RecoveryAnchor {
            message: None,
            event,
            older_cursor: None,
        })
    }
    fn epoch_update(
        &self,
        update: &grapt_session::instruction::InstructionUpdate,
    ) -> CodexInputItem {
        let mut text = String::new();
        for change in &update.changes {
            match change {
                grapt_session::instruction::InstructionChange::Value(instruction) => {
                    text.push_str(&format!(
                        "Instruction source {} replaces its previously supplied value:\n{}\n\n",
                        instruction.key.as_str(),
                        instruction.value
                    ));
                }
                grapt_session::instruction::InstructionChange::Removed { key } => {
                    text.push_str(&format!(
                        "Instruction source {} was removed; its previously supplied value no longer applies.\n\n",
                        key.as_str()
                    ));
                }
            }
        }
        CodexInputItem::Message(InputMessage {
            role: MessageRole::System,
            content: text,
        })
    }
}

impl SummarizationHost for EngineContinuationHost {
    fn window_tool_rows(&self) -> &dyn WindowToolRows {
        &EngineToolRows
    }
    fn validate_recent_units(&self, _: &[u16]) -> Result<(), RecentPreparationError> {
        Ok(())
    }
}

struct TestContinuationScratch {
    _scratch: Scratch,
    _gateway: FixtureGateway,
}

#[derive(Clone)]
struct DurableContinuation {
    gateway: InboxGateway,
    artifacts: Arc<FilesystemArtifactStore>,
    session: SessionId,
    input: MessageId,
    redeemer: Arc<Mutex<Option<grapt_provider::CompactionTarget>>>,
    compatible_reasoning: Arc<Mutex<grapt_provider::CompatibleReasoningReplay>>,
    coverage: Option<admission::DiagnosisSlot>,
}

impl DurableContinuation {
    fn new(
        gateway: InboxGateway,
        artifacts: Arc<FilesystemArtifactStore>,
        session: SessionId,
        input: MessageId,
    ) -> Self {
        Self {
            gateway,
            artifacts,
            session,
            input,
            redeemer: Arc::new(Mutex::new(None)),
            compatible_reasoning: Arc::new(Mutex::new(
                grapt_provider::CompatibleReasoningReplay::default(),
            )),
            coverage: None,
        }
    }

    fn empty_for_test(label: &str) -> Result<(Self, TestContinuationScratch), String> {
        let scratch = Scratch::new(label)?;
        let session = "ses_d2a_plan"
            .parse::<SessionId>()
            .map_err(|e| e.to_string())?;
        let input = "msg_d2a_plan"
            .parse::<MessageId>()
            .map_err(|e| e.to_string())?;
        let mut store = EventStore::open_in_memory().map_err(|e| e.to_string())?;
        store
            .elect_writer(&AggregateId::Session(session.clone()))
            .map_err(|e| e.to_string())?;
        let fg = FixtureGateway::start(store)?;
        let gateway = fg.gateway.clone();
        let artifacts = Arc::new(open_artifacts(&scratch.0.join("artifacts"))?);
        promote_test_input(&gateway, &session, &input, "hello")?;
        Ok((
            Self::new(gateway, artifacts, session, input),
            TestContinuationScratch {
                _scratch: scratch,
                _gateway: fg,
            },
        ))
    }

    fn test_gateway(&self) -> &InboxGateway {
        &self.gateway
    }

    fn select_target(&self, target: &ResolvedModelTarget, family: grapt_provider::ProtocolFamily) {
        self.select_target_with_effort(target, family, grapt_provider::EffortPolicy::default());
    }

    fn select_target_with_effort(
        &self,
        target: &ResolvedModelTarget,
        family: grapt_provider::ProtocolFamily,
        effort: grapt_provider::EffortPolicy,
    ) {
        *lock(&self.redeemer) =
            Some(grapt_provider::CompactionTarget::of(target, family).with_effort_policy(effort));
    }

    fn select_compatible_reasoning(&self, policy: grapt_provider::CompatibleReasoningReplay) {
        *lock(&self.compatible_reasoning) = policy;
    }

    fn config<'a>(
        &'a self,
        redeemer: Option<&'a grapt_provider::CompactionTarget>,
    ) -> RequestContextConfig<'a> {
        RequestContextConfig {
            artifacts: &self.artifacts,
            session: &self.session,
            input: &self.input,
            redeemer,
            compatible_reasoning: *lock(&self.compatible_reasoning),
            summary_floor: None,
            background: None,
        }
    }

    fn request_context(
        &self,
        prompt: &str,
        continuation_required: bool,
        until: Option<EventSeq>,
        provider_summaries: bool,
    ) -> Result<RequestContext, ContextError> {
        let this = self.clone();
        let prompt = prompt.to_owned();
        on_test_writer(&self.gateway, move |inbox| {
            let redeemer = lock(&this.redeemer).clone();
            let config = this.config(redeemer.as_ref());
            request_context::assemble(
                &config,
                &EngineContinuationHost,
                inbox,
                &prompt,
                continuation_required,
                until,
                provider_summaries,
            )
        })
        .map_err(ContextError::Failed)?
    }

    fn request_input(
        &self,
        prompt: &str,
        continuation_required: bool,
    ) -> Result<Vec<CodexInputItem>, String> {
        let input = self
            .request_context(prompt, continuation_required, None, true)
            .map_err(|e| e.to_string())?
            .into_positioned_input()
            .into_iter()
            .map(|(_, item)| item)
            .collect();
        Ok(input)
    }

    fn request_with_identity(
        &self,
        prompt: &str,
        continuation_required: bool,
    ) -> Result<(Vec<CodexInputItem>, Option<RequestContextIdentity>), String> {
        let (items, identity, _) = self
            .request_with_instructions(prompt, continuation_required, &[])
            .map_err(|e| e.to_string())?;
        Ok((items, identity))
    }

    fn request_with_instructions(
        &self,
        prompt: &str,
        continuation_required: bool,
        updates: &[grapt_session::instruction::InstructionUpdate],
    ) -> Result<(Vec<CodexInputItem>, Option<RequestContextIdentity>, usize), ContextError> {
        let this = self.clone();
        let (prompt, updates) = (prompt.to_owned(), updates.to_vec());
        on_test_writer(&self.gateway, move |inbox| {
            let redeemer = lock(&this.redeemer).clone();
            let config = this.config(redeemer.as_ref());
            request_context::request_with_instructions(
                &config,
                &EngineContinuationHost,
                inbox,
                &prompt,
                continuation_required,
                &updates,
            )
        })
        .map_err(ContextError::Failed)?
    }

    fn prepare_summary(
        &self,
        prompt: &str,
        compaction: &CompactionId,
        context_tokens: u64,
    ) -> Result<summarization::SummaryPreparation, summarization::PreparationError> {
        self.prepare_summary_with_coverage(
            prompt,
            compaction,
            context_tokens.saturating_sub(admission::DiagnosisSlot::SUMMARY_RESERVE),
            summarization::Coverage::Text,
        )
    }

    fn prepare_provider_summary(
        &self,
        prompt: &str,
        compaction: &CompactionId,
        context_tokens: u64,
    ) -> Result<summarization::SummaryPreparation, summarization::PreparationError> {
        self.prepare_summary_with_coverage(
            prompt,
            compaction,
            context_tokens.saturating_sub(admission::DiagnosisSlot::SUMMARY_RESERVE),
            summarization::Coverage::Provider,
        )
    }

    fn prepare_summary_with_coverage(
        &self,
        prompt: &str,
        compaction: &CompactionId,
        history_bytes: u64,
        coverage: summarization::Coverage,
    ) -> Result<summarization::SummaryPreparation, summarization::PreparationError> {
        let this = self.clone();
        let (prompt, compaction) = (prompt.to_owned(), compaction.clone());
        on_test_writer(&self.gateway, move |inbox| {
            let redeemer = lock(&this.redeemer).clone();
            let config = this.config(redeemer.as_ref());
            summarization::prepare_at(
                &config,
                this.coverage.as_ref(),
                &EngineContinuationHost,
                inbox,
                summarization::PrepareSummaryRequest {
                    prompt: &prompt,
                    compaction: &compaction,
                    history_bytes,
                    coverage,
                },
            )
        })
        .map_err(|e| {
            summarization::PreparationError::Failed(
                summarization::SummaryReadError::WindowUnreadable(ContextError::Failed(e)),
            )
        })?
    }

    fn structural_admission(&self) -> Result<Option<StructuralAdmission>, StructuralReadError> {
        let this = self.clone();
        self.gateway
            .exclusive_blocking(move |inbox| {
                structural::structural_admission(
                    inbox,
                    &this.artifacts,
                    &this.session,
                    &this.input,
                    None,
                    None,
                )
            })
            .map_err(StructuralReadError::ReadFailed)?
    }

    fn structural_boundary(&self) -> Result<Option<EventSeq>, StructuralReadError> {
        Ok(self.structural_admission()?.map(|admission| admission.seq))
    }

    fn summary_boundary(&self) -> Result<Option<EventSeq>, StructuralReadError> {
        let this = self.clone();
        self.gateway
            .exclusive_blocking(move |inbox| {
                structural::summary_boundary(
                    inbox,
                    &this.artifacts,
                    &this.session,
                    &this.input,
                    None,
                    None,
                )
            })
            .map_err(StructuralReadError::ReadFailed)?
    }
}

type FixtureAttempt = DurableAttemptOwner<'static, FilesystemArtifactStore, NoLiveSubscribers>;

struct Fixture {
    _scratch: Scratch,
    database: PathBuf,
    artifact_root: PathBuf,
    inbox: Option<FixtureGateway>,
    artifacts: Option<Arc<FilesystemArtifactStore>>,
    session: SessionId,
    input: MessageId,
}

impl Fixture {
    fn new(label: &str) -> Result<Self, String> {
        let scratch = Scratch::new(label)?;
        let database = scratch.0.join("events.sqlite3");
        let artifact_root = scratch.0.join("artifacts");
        let session = "ses_d2a_continuation"
            .parse::<SessionId>()
            .map_err(|e| e.to_string())?;
        let input = "msg_d2a_continuation"
            .parse::<MessageId>()
            .map_err(|e| e.to_string())?;
        let mut store =
            EventStore::open(&database, "d2a-continuation").map_err(|e| e.to_string())?;
        store
            .elect_writer(&AggregateId::Session(session.clone()))
            .map_err(|e| e.to_string())?;
        let inbox = FixtureGateway::start(store)?;
        let artifacts = Arc::new(open_artifacts(&artifact_root)?);
        Ok(Self {
            _scratch: scratch,
            database,
            artifact_root,
            inbox: Some(inbox),
            artifacts: Some(artifacts),
            session,
            input,
        })
    }

    async fn elect(&self, step: u32, ids: CountingIds) -> Result<FixtureAttempt, String> {
        DurableAttemptOwner::elect_owned(
            self.inbox()?.clone(),
            open_artifacts(&self.artifact_root)?,
            Arc::new(FixedClock),
            Arc::new(ids),
            NoLiveSubscribers,
            self.session.clone(),
            StepNumber::new(step).ok_or("fixture Step invalid")?,
            None,
        )
        .await
        .map_err(|e| e.to_string())
    }

    fn inbox(&self) -> Result<&InboxGateway, String> {
        self.inbox
            .as_ref()
            .map(|fg| &fg.gateway)
            .ok_or_else(|| "fixture inbox is closed".to_owned())
    }

    fn on_writer<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut LentInbox<'_>) -> R + Send + 'static,
    ) -> Result<R, String> {
        on_test_writer(self.inbox()?, work)
    }

    fn artifacts(&self) -> Result<&Arc<FilesystemArtifactStore>, String> {
        self.artifacts
            .as_ref()
            .ok_or_else(|| "fixture artifact store is closed".to_owned())
    }

    fn continuation(&self, input: MessageId) -> Result<DurableContinuation, String> {
        Ok(DurableContinuation::new(
            self.inbox()?.clone(),
            Arc::clone(self.artifacts()?),
            self.session.clone(),
            input,
        ))
    }

    fn close(&mut self) {
        drop(self.inbox.take());
        drop(self.artifacts.take());
    }

    fn reopen(&self, input: MessageId) -> Result<DurableContinuation, String> {
        let store =
            EventStore::open(&self.database, "d2a-continuation").map_err(|e| e.to_string())?;
        let inbox = FixtureGateway::start(store)?.gateway;
        let artifacts = Arc::new(open_artifacts(&self.artifact_root)?);
        Ok(DurableContinuation::new(
            inbox,
            artifacts,
            self.session.clone(),
            input,
        ))
    }

    fn capture_output(
        &self,
        output: &[u8],
    ) -> Result<(grapt_types::ArtifactRef, ToolTerminalArtifact), String> {
        let captured = self
            .artifacts()?
            .capture(
                Cursor::new(output.to_vec()),
                CaptureBound::new(MAX_BLOCK_CAPTURE_BYTES, 4096).ok_or("capture bound invalid")?,
                ArtifactKind::CapturedOutput,
                Sensitivity::Ordinary,
            )
            .map_err(|e| e.to_string())?;
        let reference = captured.reference().clone();
        let artifact = ToolTerminalArtifact::new(reference.clone(), captured.disposition())
            .ok_or_else(|| "artifact invalid".to_owned())?;
        Ok((reference, artifact))
    }

    async fn record_exchange(&self) -> Result<grapt_types::ArtifactRef, String> {
        self.record_exchange_state(true, false)
            .await?
            .ok_or_else(|| "complete exchange omitted its output artifact".to_owned())
    }

    async fn record_incomplete_exchange(&self) -> Result<(), String> {
        if self.record_exchange_state(false, false).await?.is_some() {
            return Err("incomplete exchange unexpectedly captured output".to_owned());
        }
        Ok(())
    }

    async fn record_exchange_state(
        &self,
        include_terminal: bool,
        failed_before_permission: bool,
    ) -> Result<Option<grapt_types::ArtifactRef>, String> {
        self.record_exchange_failure(include_terminal, failed_before_permission, false)
            .await
    }

    async fn record_exchange_failure(
        &self,
        include_terminal: bool,
        failed_before_permission: bool,
        interrupted: bool,
    ) -> Result<Option<grapt_types::ArtifactRef>, String> {
        self.record_exchange_named(
            include_terminal,
            failed_before_permission,
            interrupted,
            READ_TOOL,
            "read",
        )
        .await
    }

    async fn record_exchange_named(
        &self,
        include_terminal: bool,
        failed_before_permission: bool,
        interrupted: bool,
        tool: &str,
        action: &str,
    ) -> Result<Option<grapt_types::ArtifactRef>, String> {
        self.record_exchange_output(
            include_terminal,
            failed_before_permission,
            interrupted,
            tool,
            action,
            b"fixture output",
        )
        .await
    }

    async fn record_exchange_output(
        &self,
        include_terminal: bool,
        failed_before_permission: bool,
        interrupted: bool,
        tool: &str,
        action: &str,
        output: &[u8],
    ) -> Result<Option<grapt_types::ArtifactRef>, String> {
        self.record_owned_exchange_call(
            (include_terminal, failed_before_permission, interrupted),
            tool,
            action,
            output,
            r#"{"path":"fixture.txt"}"#,
            ToolExecution::Local,
        )
        .await
    }

    async fn record_owned_exchange_call(
        &self,
        (include_terminal, failed_before_permission, interrupted): (bool, bool, bool),
        tool: &str,
        _action: &str,
        output: &[u8],
        arguments: &str,
        execution: ToolExecution,
    ) -> Result<Option<grapt_types::ArtifactRef>, String> {
        promote_test_input(self.inbox()?, &self.session, &self.input, "use the tool")?;
        let mut owner = self.elect(1, CountingIds::default()).await?;
        let attempt = PhysicalAttemptId::new("pat_d2a_continuation").ok_or("attempt invalid")?;
        let call = ToolCallId::new("call_d2a_read").ok_or("call invalid")?;
        owner
            .commit(DurableFact::AttemptStarted { attempt })
            .await
            .map_err(|e| e.reason)?;
        owner
            .commit(DurableFact::Fragment {
                fragment: Box::new(AttemptFragment::ToolCalled {
                    call: call.clone(),
                    tool: tool.to_owned(),
                    input: arguments.to_owned(),
                    execution,
                    state: AdapterState::none(),
                }),
            })
            .await
            .map_err(|e| e.reason)?;
        if failed_before_permission {
            owner
                .commit(DurableFact::ToolTerminal {
                    call,
                    outcome: ToolTerminalOutcome::Failed {
                        reason: grapt_types::ToolFailureReason::EffectFailed,
                        detail: None,
                    },
                })
                .await
                .map_err(|e| e.reason)?;
            owner
                .commit(DurableFact::StepEnded {
                    finish: FinishReason::ToolCalls,
                })
                .await
                .map_err(|e| e.reason)?;
            return Ok(None);
        }
        if !include_terminal {
            if interrupted {
                owner
                    .commit(DurableFact::StepFailed {
                        failure: grapt_runtime::StepFailure::new(
                            grapt_types::StepTerminalReason::Interrupted {
                                by: grapt_types::InterruptionSource::User,
                            },
                            "fixture lost tool outcome",
                        ),
                    })
                    .await
                    .map_err(|e| e.reason)?;
            }
            return Ok(None);
        }
        let (reference, artifact) = self.capture_output(output)?;
        owner
            .commit(DurableFact::ToolTerminal {
                call,
                outcome: ToolTerminalOutcome::Completed {
                    output: Some(artifact),
                },
            })
            .await
            .map_err(|e| e.reason)?;
        owner
            .commit(DurableFact::StepEnded {
                finish: FinishReason::ToolCalls,
            })
            .await
            .map_err(|e| e.reason)?;
        Ok(Some(reference))
    }
}

struct EngineHistorySource<'a> {
    store: &'a EventStore,
    artifacts: &'a FilesystemArtifactStore,
    session: &'a SessionId,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct HistoryErr(String);

impl Source for EngineHistorySource<'_> {
    type Error = HistoryErr;

    fn output(&self, call: &ToolCallId) -> Result<String, HistoryErr> {
        let window = BoundedWindow {
            from: None,
            until: None,
            max_rows: MAX_CONTINUATION_ROWS,
        };
        let calls = stored_calls_for(
            self.store,
            self.session,
            self.artifacts,
            window,
            Some(call),
            None,
        )
        .map_err(|e| HistoryErr(e.to_string()))?;
        if !calls.iter().any(|c| c.call == *call) {
            return Err(HistoryErr(format!(
                "no settled call {call} in this session; list calls with {{}} to find one"
            )));
        }
        let rows = model_terminals(
            self.store,
            self.session,
            (None, None),
            Some(call),
            MAX_CONTINUATION_ROWS,
        )
        .map_err(|e| HistoryErr(e.to_string()))?;
        let mut unreadable = false;
        let mut raw_rows = Vec::new();
        for row in rows {
            if matches!(row.terminal, StoredTerminal::Unreadable { .. }) && row.names_target {
                unreadable = true;
            }
            raw_rows.push((row.seq, row.terminal));
        }
        let outputs = tool_outputs::assemble_raw_outputs(
            &EngineToolOutputHost,
            raw_rows,
            self.artifacts,
            None,
            None,
            false,
        )
        .map_err(|e| HistoryErr(e.to_string()))?;
        if let Some(out) = outputs.into_iter().find(|o| o.call == *call) {
            return Ok(out.output);
        }
        if unreadable {
            return Ok(UNREADABLE_OUTCOME.to_owned());
        }
        Err(HistoryErr(format!("call {call} is not settled")))
    }

    fn calls_after(&self, cursor: EventSeq, limit: usize) -> Result<Vec<CallRow>, HistoryErr> {
        let cursor = i64::try_from(cursor.value()).map_err(|e| HistoryErr(e.to_string()))?;
        let limit = i64::try_from(limit).map_err(|e| HistoryErr(e.to_string()))?;
        let visible = grapt_store::history_visibility::HistoryVisibility::read(
            self.store.connection(),
            self.session,
        )
        .map_err(|e| HistoryErr(e.to_string()))?
        .sql("e.seq");
        let mut stmt = self
            .store
            .connection()
            .prepare(&format!(
                "SELECT e.seq, e.data FROM event e
                 WHERE e.aggregate_family = 'session' AND e.aggregate_id = ?1 AND {visible}
                   AND e.seq > ?2 AND e.type = 'session.content.appended.1'
                   AND CASE WHEN json_valid(e.data) = 0 THEN 1
                            WHEN json_type(e.data, '$.item.kind') IS NOT 'text' THEN 1
                            WHEN json_extract(e.data, '$.item.kind') = 'tool' THEN 1
                            ELSE 0 END = 1
                 ORDER BY e.seq LIMIT ?3"
            ))
            .map_err(|e| HistoryErr(e.to_string()))?;
        let mapped = stmt
            .query_map((self.session.as_str(), cursor, limit), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| HistoryErr(e.to_string()))?;
        let mut rows = Vec::new();
        for row in mapped {
            let (seq, data) = row.map_err(|e| HistoryErr(e.to_string()))?;
            let seq = u64::try_from(seq).map_err(|e| HistoryErr(e.to_string()))?;
            rows.push(CallRow {
                seq: EventSeq::new(seq),
                data,
            });
        }
        Ok(rows)
    }

    fn metadata(
        &self,
        seq: EventSeq,
        message: &MessageId,
        target: &ToolCallId,
    ) -> Result<Option<ListMetadata>, HistoryErr> {
        let rows = model_terminals(
            self.store,
            self.session,
            (None, None),
            Some(target),
            MAX_CONTINUATION_ROWS,
        )
        .map_err(|e| HistoryErr(e.to_string()))?;
        let mut terminal = None;
        let mut unreadable = false;
        for row in rows {
            let fact = match row.terminal {
                StoredTerminal::Readable(fact) => fact,
                StoredTerminal::Unreadable { .. } => {
                    unreadable |= row.names_target;
                    continue;
                }
            };
            if fact.call() != target {
                return Err(HistoryErr("foreign terminal".into()));
            }
            if terminal.is_some() {
                return Err(HistoryErr("duplicate terminal".into()));
            }
            terminal = Some(match fact.outcome() {
                ToolTerminalOutcome::Completed { output } => (
                    Outcome::Completed,
                    output.as_ref().map_or(0, |a| a.reference().length()),
                ),
                ToolTerminalOutcome::Failed { reason, detail } => (
                    Outcome::Failed,
                    detail.as_ref().map_or_else(
                        || tool_outputs::failure_line(*reason).len() as u64,
                        |a| a.reference().length(),
                    ),
                ),
                ToolTerminalOutcome::Cancelled { .. } | ToolTerminalOutcome::ResultMissing => {
                    (Outcome::Failed, 0)
                }
            });
        }
        let Some((outcome, output_bytes)) = terminal
            .or_else(|| unreadable.then(|| (Outcome::Failed, UNREADABLE_OUTCOME.len() as u64)))
        else {
            return Ok(None);
        };
        let reused =
            ReusedCalls::read(self.store, self.session).map_err(|e| HistoryErr(e.to_string()))?;
        let recorded = reused.recorded(target);
        let identities = read_identities(
            self.store,
            self.session,
            (None, None),
            Some(&recorded),
            MAX_CONTINUATION_ROWS,
            &reused,
        )
        .map_err(|e| HistoryErr(e.to_string()))?;
        let identity = identities.iter().find(|h| h.call == *target);
        if identity.is_some_and(|h| h.message != *message || h.seq >= seq.value()) {
            return Err(HistoryErr("identity out of order".into()));
        }
        Ok(Some(ListMetadata {
            name: identity
                .map_or("unavailable tool", |h| h.tool.as_str())
                .to_owned(),
            outcome,
            output_bytes,
        }))
    }
}

fn writer_history(
    gateway: &InboxGateway,
    artifacts: &Arc<FilesystemArtifactStore>,
    session: &SessionId,
    call: Option<&ToolCallId>,
    cursor: Option<u64>,
    offset: Option<u64>,
) -> Result<Vec<u8>, String> {
    let (artifacts, session, call) = (Arc::clone(artifacts), session.clone(), call.cloned());
    on_test_writer(gateway, move |inbox| {
        let source = EngineHistorySource {
            store: inbox.store(),
            artifacts: &artifacts,
            session: &session,
        };
        crate::page(&source, call.as_ref(), cursor, offset).map_err(|e| e.to_string())
    })?
}

fn assert_exchange(input: &[CodexInputItem]) -> Result<(), String> {
    assert_eq!(input.len(), 4);
    assert_eq!(input[1], CodexInputItem::AssistantResponseStart);
    assert_eq!(
        input.first(),
        Some(&CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: "use the tool".to_owned(),
        }))
    );
    let Some(CodexInputItem::ToolCall {
        call,
        tool,
        arguments,
    }) = input.get(2)
    else {
        return Err("reloaded input omitted its function_call".to_owned());
    };
    assert_eq!(call.as_str(), "call_d2a_read");
    assert_eq!(tool.as_str(), READ_TOOL);
    assert_eq!(arguments.as_str(), r#"{"path":"fixture.txt"}"#);
    let Some(CodexInputItem::ToolOutput { call, output, .. }) = input.get(3) else {
        return Err("reloaded input omitted its function_call_output".to_owned());
    };
    assert_eq!(call.as_str(), "call_d2a_read");
    assert_eq!(output.as_str(), "fixture output");
    Ok(())
}

fn projection_target() -> Result<ResolvedModelTarget, String> {
    let provider = ProviderId::new("openai").ok_or("provider")?;
    let model = ModelId::new("gpt-5-codex").ok_or("model")?;
    let base = BaseModelId::new("gpt-5-codex").ok_or("base model")?;
    let model_family = ModelFamilyId::new("openai").ok_or("model family")?;
    let version = ModelCatalogVersion::new("real-model-headless-test").ok_or("catalog version")?;
    let catalog = ModelCatalog::load(
        version,
        vec![ModelCatalogRecord::new(
            provider.clone(),
            model.clone(),
            base,
            model_family,
            None,
        )],
    )
    .ok_or("catalog")?;
    let registry = ModelRegistry::install(catalog);
    let route = ModelRouteId::new("route_product").ok_or("route")?;
    let account = AccountId::new("acct_product").ok_or("account")?;
    let credential_version = CredentialVersion::new("v1").ok_or("credential version")?;
    let policy = PolicyVersion::new("policy_product").ok_or("policy")?;
    registry
        .issue(
            &provider,
            &model,
            None,
            RoutingRequest {
                route,
                account,
                credential_version,
                policy,
            },
        )
        .map_err(|e| format!("target issuance refused: {e:?}"))
}

fn raw_conn(fixture: &Fixture) -> Result<rusqlite::Connection, String> {
    rusqlite::Connection::open(&fixture.database).map_err(|e| e.to_string())
}

fn capture(
    artifacts: &FilesystemArtifactStore,
    text: &str,
) -> Result<grapt_types::ArtifactRef, String> {
    let bound = CaptureBound::new(MAX_SUMMARY_BYTES, 4096).ok_or("capture bound")?;
    let captured = artifacts
        .capture(
            Cursor::new(text.as_bytes()),
            bound,
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        )
        .map_err(|e| e.to_string())?;
    if !captured.disposition().is_complete() {
        return Err("fixture capture truncated".to_owned());
    }
    Ok(captured.reference().clone())
}

fn anchor_descriptor(
    fixture: &Fixture,
    compaction: &str,
    from: u64,
    source_head: u64,
) -> Result<CompactionDescriptor, String> {
    let summary = capture(fixture.artifacts()?, "Summarized the first window.")?;
    let sel = capture(
        fixture.artifacts()?,
        &Selection {
            session: fixture.session.clone(),
            input: fixture.input.clone(),
            compaction: CompactionId::new(compaction).ok_or("compaction id")?,
            from,
            source_head,
            admission: None,
            server: None,
            summary_plan: None,
        }
        .encode()
        .to_string(),
    )?;
    CompactionDescriptor::new(CompactionDescriptorParts {
        id: CompactionId::new(compaction).ok_or("compaction id")?,
        source_session: fixture.session.clone(),
        source_epoch: ContextEpoch::FIRST,
        target_window: ContextWindowId::new("srp-window").ok_or("window")?,
        target_epoch: ContextEpoch::new(1),
        trigger: CompactionTrigger::ContextOverflow,
        retention_policy: RetentionPolicyVersion::new(RETENTION_POLICY).ok_or("policy")?,
        summary: CompactionSummary::ClientReadable { artifact: summary },
        retained: RetainedHistory::DeterministicSelection {
            descriptor: sel.clone(),
        },
        baseline: sel.clone(),
        next_request: NextRequestRef::new(StepNumber::new(1).ok_or("step")?, sel),
    })
    .map_err(|error| format!("anchor descriptor: {error:?}"))
}

fn commit_descriptor(
    fixture: &Fixture,
    event_id: &str,
    descriptor: &CompactionDescriptor,
) -> Result<(), String> {
    let id: EventId = event_id
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let aggregate = AggregateId::Session(fixture.session.clone());
    let descriptor = descriptor.clone();
    fixture.on_writer(move |inbox| {
        let held = inbox.store().held_writers();
        let tx = inbox
            .store_mut()
            .governed_transaction()
            .map_err(|e| e.to_string())?;
        grapt_store::compaction::record(
            &tx,
            &id,
            held.token(&aggregate).map_err(|e| e.to_string())?,
            1_788_220_800_001,
            grapt_store::compaction::CompactionAttempt::Settled(&descriptor),
            &mut [],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?.discard();
        Ok(())
    })?
}

fn on_fixture<R: Send + 'static>(
    fixture: &Fixture,
    work: impl FnOnce(&LentInbox<'_>, &FilesystemArtifactStore, &SessionId) -> R + Send + 'static,
) -> Result<R, String> {
    let artifacts = Arc::clone(fixture.artifacts()?);
    let session = fixture.session.clone();
    fixture.on_writer(move |inbox| work(inbox, &artifacts, &session))
}

async fn step_owner(fixture: &Fixture, step: u32) -> Result<FixtureAttempt, String> {
    let mut owner = fixture
        .elect(step, CountingIds(AtomicU64::new(u64::from(step) << 16)))
        .await?;
    owner
        .commit(DurableFact::AttemptStarted {
            attempt: PhysicalAttemptId::new(format!("swr-attempt-{step}")).ok_or("attempt")?,
        })
        .await
        .map_err(|e| e.reason)?;
    Ok(owner)
}

async fn settled_step(
    fixture: &Fixture,
    step: u32,
    calls: usize,
    label: &str,
) -> Result<(), String> {
    let mut owner = step_owner(fixture, step).await?;
    for index in 0..calls {
        let call = ToolCallId::new(format!("{label}-{step}-{index}")).ok_or("call")?;
        owner
            .commit(DurableFact::Fragment {
                fragment: Box::new(AttemptFragment::ToolCalled {
                    call: call.clone(),
                    tool: READ_TOOL.to_owned(),
                    input: "{}".to_owned(),
                    execution: ToolExecution::Local,
                    state: AdapterState::none(),
                }),
            })
            .await
            .map_err(|e| e.to_string())?;
        owner
            .commit(DurableFact::ToolTerminal {
                call,
                outcome: ToolTerminalOutcome::Completed { output: None },
            })
            .await
            .map_err(|e| e.to_string())?;
    }
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::ToolCalls,
        })
        .await
        .map_err(|e| e.to_string())
}

fn append_malformed_session_event(
    fixture: &Fixture,
    event_id: &str,
    kind: &str,
    version: u32,
) -> Result<(), String> {
    let id: EventId = event_id
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let session = fixture.session.clone();
    let kind = kind.to_owned();
    let version = grapt_types::EventVersion::new(version).ok_or("version")?;
    fixture.on_writer(move |inbox| {
        let aggregate = AggregateId::Session(session);
        let writer = inbox
            .store()
            .fencing_token(&aggregate)
            .map_err(|e| e.to_string())?;
        let data = serde_json::json!({"placeholder": true});
        inbox
            .store_mut()
            .append(
                grapt_store::AppendInput {
                    id: &id,
                    aggregate,
                    writer,
                    kind_name: &kind,
                    version,
                    created_ms: 1_788_220_800_500,
                    data: &data,
                },
                &mut [],
            )
            .map_err(|e| e.to_string())?
            .1
            .discard();
        Ok(())
    })?
}

fn record_retired_mail(
    store: &mut EventStore,
    claim: &grapt_store::RemoteMailWakeClaim,
    session: &SessionId,
    text: &str,
    created_ms: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let id = "evt_retired_wake".parse()?;
    let aggregate = AggregateId::Session(session.clone());
    let writer = store.fencing_token(&aggregate)?;
    let data = serde_json::json!({
        "sessionID": session.as_str(),
        "inputID": "msg_retired_wake",
        "input": {
            "type": "synthetic",
            "rustAuthorized": true,
            "delivery": "queue",
            "nativeMailWake": true,
            "nativeMailTarget": null,
            "data": {"text": text, "description": "Native inbox wake", "metadata": claim.metadata()}
        }
    });
    let tx = store.governed_transaction()?;
    EventStore::append_within(
        &tx,
        grapt_store::AppendInput {
            id: &id,
            aggregate,
            writer,
            kind_name: "session.input.admitted",
            version: grapt_types::EventVersion::new(1).ok_or("version")?,
            created_ms,
            data: &data,
        },
        &mut [&mut grapt_session::inbox::InboxProjector],
    )?;
    claim.consume_within(&tx)?;
    tx.commit()?.discard();
    Ok(())
}

mod compatible_replay;
mod core_continuation;
mod fork_nested;
mod history_fetch;
mod hosted;
mod instruction_epochs;
mod mail;
mod provider_compaction_tests;
mod reasoning_tests;
mod recent_window;
mod response_groups;
mod retained_request;
mod retried_response_order;
mod signed_tests;
mod split_exchange;
mod summary_guard;
mod summary_owner_tests;
mod summary_tests;
mod sustained_engine_tests;
mod working_set;
