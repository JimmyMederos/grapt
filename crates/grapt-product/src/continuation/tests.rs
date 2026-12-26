use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use grapt_permission::{
    PermissionCreateEffect, PermissionHttpSource, PermissionHttpState, PermissionOwner,
};
use grapt_provider::{AdapterState, AttemptFragment, FinishReason, ToolExecution};
use grapt_runtime::{
    AttemptOwner, DurableAttemptOwner, DurableFact, NoLiveSubscribers, MAX_BLOCK_CAPTURE_BYTES,
};
use grapt_store::artifact::{ArtifactKind, CaptureBound, Sensitivity};
use grapt_store::AggregateId;
use grapt_types::{
    AgentId, AuthenticatedClientId, ClockAuthority, EventId, IdAuthority, IdToken, PermissionId,
    PhysicalAttemptId, ProjectId, StepNumber, Timestamp, ToolTerminalArtifact,
};

use super::*;
mod accumulation;
mod background;
mod codemode_failure;
mod corrupt_outputs;
mod exchange_fixture;
mod facts_bound;
mod history_batches;
mod history_page;
mod history_replay_omissions;
mod image_failure;
mod local_capacity;
mod lost_call;
mod msys_history;
mod msys_rejection;
mod nested;
pub(super) mod original_users;
mod partial_plan_capacity;
mod read_capacity;
mod recent;
mod recent_bounds;
mod recent_overflow;
mod requested_compaction;
pub(crate) mod response_groups;
mod reused_call_ids;
mod structural_bounds;
mod structural_request;
mod user_images;

pub(super) use grapt_engine::continuation::artifact_reads::FETCHED_BYTES;
pub(super) mod shell_preview;
mod sustained_defects;
mod working_set {
    use super::sustained_defects::step_owner;
    use super::*;

    pub(super) async fn output_step(
        fixture: &Fixture,
        step: u32,
        text: &str,
    ) -> Result<(), String> {
        let mut owner = step_owner(fixture, step).await?;
        let call = ToolCallId::new(format!("working-{step}")).ok_or("call")?;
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
            .map_err(|error| error.to_string())?;
        let captured = fixture
            .artifacts()?
            .capture(
                Cursor::new(text.as_bytes()),
                CaptureBound::new(64 * 1024, 4096).ok_or("output capture bound")?,
                ArtifactKind::CapturedOutput,
                Sensitivity::Ordinary,
            )
            .map_err(|error| error.to_string())?;
        let output =
            ToolTerminalArtifact::new(captured.reference().clone(), captured.disposition())
                .ok_or("output artifact")?;
        owner
            .commit(DurableFact::ToolTerminal {
                call,
                outcome: ToolTerminalOutcome::Completed {
                    output: Some(output),
                },
            })
            .await
            .map_err(|error| error.to_string())?;
        owner
            .commit(DurableFact::StepEnded {
                finish: FinishReason::ToolCalls,
            })
            .await
            .map_err(|error| error.to_string())
    }
}

static FIXTURE_ORDINAL: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
pub(super) struct FixedClock;

impl ClockAuthority for FixedClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(1_788_220_800_000)
    }
}

#[derive(Debug, Default)]
pub(super) struct CountingIds(pub(super) AtomicU64);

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
            "grapt-d2a-durable-continuation-{}-{label}-{ordinal}",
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

pub(super) struct Fixture {
    _scratch: Scratch,
    database: PathBuf,
    pub(super) artifact_root: PathBuf,
    inbox: Option<FixtureGateway>,
    artifacts: Option<Arc<FilesystemArtifactStore>>,
    pub(super) session: SessionId,
    input: MessageId,
}

type FixtureAttempt = DurableAttemptOwner<'static, FilesystemArtifactStore, NoLiveSubscribers>;

impl Fixture {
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
        .map_err(|error| error.to_string())
    }

    pub(super) fn new(label: &str) -> Result<Self, String> {
        let scratch = Scratch::new(label)?;
        let database = scratch.0.join("events.sqlite3");
        let artifact_root = scratch.0.join("artifacts");
        let session = "ses_d2a_continuation"
            .parse::<SessionId>()
            .map_err(|error| error.to_string())?;
        let input = "msg_d2a_continuation"
            .parse::<MessageId>()
            .map_err(|error| error.to_string())?;
        let mut store =
            EventStore::open(&database, "d2a-continuation").map_err(|error| error.to_string())?;
        PermissionHttpState::initialize(&mut store).map_err(|error| error.to_string())?;
        store
            .elect_writer(&AggregateId::Session(session.clone()))
            .map_err(|error| error.to_string())?;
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

    pub(super) fn inbox(&self) -> Result<&InboxGateway, String> {
        self.inbox
            .as_ref()
            .map(|inbox| &inbox.gateway)
            .ok_or_else(|| "fixture inbox is closed".to_owned())
    }

    /// Run `work` on the fixture's writer thread and wait for it.
    pub(super) fn on_writer<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut grapt_session::inbox::LentInbox<'_>) -> R + Send + 'static,
    ) -> Result<R, String> {
        super::test_support::on_test_writer(self.inbox()?, work)
    }

    pub(super) fn artifacts(&self) -> Result<&Arc<FilesystemArtifactStore>, String> {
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

    fn ask_permission(
        &self,
        event_raw: &str,
        permission_raw: &str,
        call: &ToolCallId,
    ) -> Result<(), String> {
        self.ask_permission_for(event_raw, permission_raw, call, "read")
    }

    /// The same, with the recorded ACTION chosen. An MCP permission records
    /// its published qualified name here, not a built-in verb.
    fn ask_permission_for(
        &self,
        event_raw: &str,
        permission_raw: &str,
        call: &ToolCallId,
        action: &str,
    ) -> Result<(), String> {
        let event = event_raw
            .parse::<EventId>()
            .map_err(|error| error.to_string())?;
        let permission = permission_raw
            .parse::<PermissionId>()
            .map_err(|error| error.to_string())?;
        let client = AuthenticatedClientId::new("client_d2a_continuation")
            .ok_or_else(|| "client identity was refused".to_owned())?;
        let agent = AgentId::new("agt_d2a_continuation")
            .ok_or_else(|| "agent identity was refused".to_owned())?;
        let project = ProjectId::new("prj_d2a_continuation")
            .ok_or_else(|| "project identity was refused".to_owned())?;
        let source = PermissionHttpSource::Tool {
            message_id: self.input.as_str().to_owned(),
            call_id: call.as_str().to_owned(),
        };
        let (session, action) = (self.session.clone(), action.to_owned());
        let effect = self.on_writer(move |inbox| {
            let owner = PermissionOwner {
                subject: "human-d2a-continuation",
                client: &client,
            };
            PermissionHttpState::default()
                .create(
                    inbox.store_mut(),
                    &owner,
                    &event,
                    &permission,
                    &session,
                    &agent,
                    &[],
                    &project,
                    &action,
                    &["fixture.txt".to_owned()],
                    None,
                    None,
                    Some(&source),
                    1_788_220_800_002,
                )
                .map_err(|error| error.to_string())
        })??;
        if effect != PermissionCreateEffect::Ask {
            return Err("permission fixture unexpectedly bypassed its ask".to_owned());
        }
        Ok(())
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

    /// The same, with the identity's recorded TOOL NAME and its permission's
    /// recorded ACTION chosen, so a witness can make the two disagree. They
    /// describe one event, so a history where they differ is corrupt.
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
        self.record_exchange_call(
            (include_terminal, failed_before_permission, interrupted),
            tool,
            action,
            output,
            r#"{"path":"fixture.txt"}"#,
        )
        .await
    }

    /// The same, with the call's stored arguments chosen.
    async fn record_exchange_call(
        &self,
        (include_terminal, failed_before_permission, interrupted): (bool, bool, bool),
        tool: &str,
        action: &str,
        output: &[u8],
        arguments: &str,
    ) -> Result<Option<grapt_types::ArtifactRef>, String> {
        self.record_owned_exchange_call(
            (include_terminal, failed_before_permission, interrupted),
            tool,
            action,
            output,
            arguments,
            ToolExecution::Local,
        )
        .await
    }

    fn close(&mut self) {
        drop(self.inbox.take());
        drop(self.artifacts.take());
    }

    fn reopen(&self, input: MessageId) -> Result<DurableContinuation, String> {
        let store = EventStore::open(&self.database, "d2a-continuation")
            .map_err(|error| error.to_string())?;
        // The continuation's handle keeps the reopened writer serving.
        let inbox = FixtureGateway::start(store)?.gateway;
        let artifacts = Arc::new(open_artifacts(&self.artifact_root)?);
        Ok(DurableContinuation::new(
            inbox,
            artifacts,
            self.session.clone(),
            input,
        ))
    }
}

/// A live writer over the fixture database and the handle tests share.
/// A fixture over another owner's writer, such as an application's, holds
/// only its handle.
struct FixtureGateway {
    _owner: Option<crate::application::test_gateway::TestGateway>,
    gateway: InboxGateway,
}

impl FixtureGateway {
    fn start(store: EventStore) -> Result<Self, String> {
        let owner = crate::application::test_gateway::TestGateway::start(store)?;
        let gateway = owner.gateway();
        Ok(Self {
            _owner: Some(owner),
            gateway,
        })
    }

    fn over(gateway: InboxGateway) -> Self {
        Self {
            _owner: None,
            gateway,
        }
    }
}

/// `call`'s projection, read on `gateway`'s writer.
fn writer_tool_projection(
    gateway: &InboxGateway,
    artifacts: &Arc<FilesystemArtifactStore>,
    session: &SessionId,
    call: &ToolCallId,
) -> Result<ToolProjection, String> {
    let (artifacts, session, call) = (Arc::clone(artifacts), session.clone(), call.clone());
    super::test_support::on_test_writer(gateway, move |inbox| {
        tool_projection(inbox.store(), &artifacts, &session, &call).map_err(String::from)
    })?
}

/// The history tool's answer, read on `gateway`'s writer.
fn writer_history(
    gateway: &InboxGateway,
    artifacts: &Arc<FilesystemArtifactStore>,
    session: &SessionId,
    call: Option<&ToolCallId>,
    cursor: Option<u64>,
    offset: Option<u64>,
) -> Result<Vec<u8>, String> {
    let (artifacts, session, call) = (Arc::clone(artifacts), session.clone(), call.cloned());
    super::test_support::on_test_writer(gateway, move |inbox| {
        history(
            inbox.store(),
            &artifacts,
            &session,
            call.as_ref(),
            cursor,
            offset,
        )
        .map_err(String::from)
    })?
}

fn writer_history_artifact(
    gateway: &InboxGateway,
    artifacts: &Arc<FilesystemArtifactStore>,
    session: &SessionId,
    call: Option<&ToolCallId>,
    artifact: Option<&grapt_types::ArtifactId>,
    offset: Option<u64>,
    limit: Option<usize>,
) -> Result<Vec<u8>, String> {
    let (artifacts, session, call, artifact) = (
        Arc::clone(artifacts),
        session.clone(),
        call.cloned(),
        artifact.cloned(),
    );
    super::test_support::on_test_writer(gateway, move |inbox| {
        history_tool::history_artifact(
            inbox.store(),
            &artifacts,
            &session,
            call.as_ref(),
            artifact.as_ref(),
            offset,
            limit,
        )
        .map_err(String::from)
    })?
}

fn open_artifacts(root: &Path) -> Result<FilesystemArtifactStore, String> {
    FilesystemArtifactStore::open(
        root,
        b"d2a-continuation-test-key".to_vec(),
        Box::new(FixedClock),
    )
    .map_err(|error| error.to_string())
}

#[tokio::test]
async fn failure_before_permission_keeps_identity_output_and_reopen_truth() -> Result<(), String> {
    let mut fixture = Fixture::new("failure-before-permission")?;
    fixture.record_exchange_state(true, true).await?;
    let call = ToolCallId::new("call_d2a_read").ok_or("invalid fixture call")?;
    let projection = writer_tool_projection(
        fixture.inbox()?,
        fixture.artifacts()?,
        &fixture.session,
        &call,
    )?;
    assert_eq!(projection.name, READ_TOOL);
    assert_eq!(
        projection.error.as_deref(),
        Some("Tool failed: EffectFailed")
    );
    assert!(projection.settled);
    let expected = fixture
        .continuation(fixture.input.clone())?
        .request_input("use the tool", true)?;
    assert!(
        matches!(expected.get(2), Some(CodexInputItem::ToolCall { tool, .. }) if tool.as_str() == READ_TOOL)
    );
    assert!(
        matches!(expected.get(3), Some(CodexInputItem::ToolOutput { output, .. }) if output.as_str() == "Tool failed: EffectFailed")
    );
    fixture.close();
    assert_eq!(
        fixture
            .reopen(fixture.input.clone())?
            .request_input("use the tool", true)?,
        expected
    );
    Ok(())
}

/// Benchmark B01 (2026-10-07): one stored call whose arguments were "" failed
/// every history read, and with it the turn. Malformed arguments are now a
/// diagnostic beside the call; the durable outcome still decides its state
/// (review HOLD on b0d40602).
#[tokio::test]
async fn a_stored_call_with_unparseable_arguments_keeps_its_durable_outcome() -> Result<(), String>
{
    // (arguments, include_terminal, failed_before_permission, step_terminal)
    // -> public status and whether the diagnostic is reported.
    let cases = [
        (r#"[1]"#, true, false, true, "completed", true),
        ("{not json", false, false, false, "running", true),
        ("{not json", true, true, true, "error", true),
        ("", true, false, true, "completed", false),
        ("  ", true, false, true, "completed", false),
    ];
    for (index, (arguments, terminal, failed, step_terminal, status, reported)) in
        cases.into_iter().enumerate()
    {
        let fixture = Fixture::new(&format!("invalid-arguments-{index}"))?;
        fixture
            .record_exchange_call(
                (terminal, failed, false),
                READ_TOOL,
                "read",
                b"fixture output",
                arguments,
            )
            .await?;
        let call = ToolCallId::new("call_d2a_read").ok_or("invalid fixture call")?;
        let projection = writer_tool_projection(
            fixture.inbox()?,
            fixture.artifacts()?,
            &fixture.session,
            &call,
        )?;
        assert_eq!(projection.input, serde_json::json!({}), "{arguments:?}");
        let state: serde_json::Value = serde_json::from_str(&crate::history_json::tool_state_json(
            &projection,
            fixture.artifacts()?,
            step_terminal,
        )?)
        .map_err(|error| error.to_string())?;
        assert_eq!(state["status"], status, "{arguments:?}: {state}");
        assert_eq!(
            state["metadata"]["inputError"]
                .as_str()
                .is_some_and(|error| error.starts_with("Invalid tool arguments: ")),
            reported,
            "{arguments:?}: {state}"
        );
        match status {
            "completed" => assert_eq!(
                state["content"][0]["text"], "fixture output",
                "{arguments:?}: a recorded output was lost: {state}"
            ),
            "error" => assert_eq!(
                state["error"]["message"], "Tool failed: EffectFailed",
                "{arguments:?}: the recorded failure lost precedence: {state}"
            ),
            _ => {}
        }
        // A settled exchange still rebuilds the provider history; an
        // unsettled one is refused for its missing terminal, as before.
        if terminal {
            fixture
                .continuation(fixture.input.clone())?
                .request_input("use the tool", true)?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn duplicate_permission_call_refuses_continuation() -> Result<(), String> {
    let fixture = Fixture::new("duplicate")?;
    fixture.record_exchange().await?;
    let call =
        ToolCallId::new("call_d2a_read").ok_or_else(|| "call identity was refused".to_owned())?;
    fixture.ask_permission(
        "evt_d2a_permission_duplicate",
        "per_d2a_permission_duplicate",
        &call,
    )?;
    let refusal = fixture
        .continuation(fixture.input.clone())?
        .request_input("use the tool", true)
        .err()
        .ok_or_else(|| "duplicate durable call evidence was accepted".to_owned())?;
    assert!(refusal.contains("duplicate permission asks"));
    Ok(())
}

/// AN MCP TOOL'S DURABLE ACTION IS ITS PUBLISHED QUALIFIED NAME.
///
/// Reconstruction refused every action that was not one of the three built-ins,
/// so a Session could not be replanned after an approved MCP call: the tool
/// ran, returned its result, and the next Step's plan was refused because this
/// function did not recognise the recorded name. Measured live as
/// `unknown durable action "journey_journey_echo"`.
#[test]
fn an_mcp_qualified_action_reconstructs_to_its_recorded_name() {
    let call = match ToolCallId::new("call_reconstructed") {
        Some(call) => call,
        None => panic!("the witness needs a usable call id"),
    };
    match super::tool_name("journey_journey_echo", &call) {
        Ok(name) => assert_eq!(name.as_str(), "journey_journey_echo"),
        Err(refusal) => panic!("a recorded MCP action must reconstruct: {refusal}"),
    }
}

/// The built-in vocabulary is its own and keeps its mappings. Without this the
/// change above is satisfied by returning the action verbatim for everything,
/// which would reinterpret historical edits as the new create-only write tool.
#[test]
fn the_built_in_actions_keep_their_own_mappings() {
    let call = match ToolCallId::new("call_builtin") {
        Some(call) => call,
        None => panic!("the witness needs a usable call id"),
    };
    for (action, expected) in [
        ("read", super::READ_TOOL),
        ("write", super::EDIT_TOOL),
        ("fs.modify", super::EDIT_TOOL),
        ("fs.create", super::WRITE_TOOL),
        ("fs.overwrite", super::WRITE_TOOL),
        ("shell", super::SHELL_TOOL),
    ] {
        match super::tool_name(action, &call) {
            Ok(name) => assert_eq!(name.as_str(), expected, "{action} mapped wrongly"),
            Err(refusal) => panic!("{action} must still map: {refusal}"),
        }
    }
}

/// A corrupt action is still a refusal. Carrying the recorded name through is
/// not the same as accepting anything.
#[test]
fn an_empty_durable_action_is_refused() {
    let call = match ToolCallId::new("call_corrupt") {
        Some(call) => call,
        None => panic!("the witness needs a usable call id"),
    };
    match super::tool_name("", &call) {
        Ok(name) => panic!("an empty action must not reconstruct: {}", name.as_str()),
        Err(refusal) => assert!(
            refusal.to_string().contains("unusable durable action"),
            "{refusal}"
        ),
    }
}

/// A RECORDED IDENTITY THAT DISAGREES WITH ITS OWN PERMISSION IS REFUSED.
///
/// Carrying the recorded qualified name through `tool_name` made non-built-in
/// actions reconstructable. That must not make them TRUSTED: the identity
/// written when the tool was called and the action recorded on its permission
/// describe the same event, and a history where they disagree is corrupt.
///
/// This is the counterexample for that fix. Without the agreement check a
/// replay could attribute a completed call to a tool the permission never
/// authorised, which is exactly the shape an approval exists to prevent.
#[tokio::test]
async fn a_recorded_identity_conflicting_with_its_permission_is_refused() -> Result<(), String> {
    let scratch = Fixture::new("conflicting-name")?;
    let call = ToolCallId::new("call_d2a_read").ok_or_else(|| "call refused".to_owned())?;
    // The identity says one qualified name; the permission records another.
    scratch
        .record_exchange_named(
            true,
            false,
            false,
            "journey_journey_echo",
            "journey_other_tool",
        )
        .await?;
    let _ = call;

    // The reconstruction happens when the continuation BUILDS ITS INPUT, not
    // when it is constructed. Asserting on construction alone would have
    // passed for a product that never checked anything.
    let continuation = scratch.continuation(scratch.input.clone())?;
    match continuation.request_input("use the tool", true) {
        Ok(_) => Err("a conflicting identity and permission must be refused".to_owned()),
        Err(refusal) => {
            assert!(
                refusal.contains("conflicts with its permission action"),
                "the refusal must name the conflict: {refusal}"
            );
            Ok(())
        }
    }
}

#[path = "signed_tests.rs"]
mod signed_tests;

#[tokio::test]
async fn fu11_new_coding_actions_survive_history_reopen() -> Result<(), String> {
    for (name, action) in [("glob", "glob"), ("grep", "grep"), ("write", "fs.create")] {
        let mut fixture = Fixture::new(&format!("fu-replay-{name}"))?;
        fixture
            .record_exchange_named(true, false, false, name, action)
            .await?;
        fixture.close();
        let reopened = fixture.reopen(fixture.input.clone())?;
        let context = reopened.request_input("use the tool", true)?;
        let Some(CodexInputItem::ToolCall { call, tool, .. }) = context.get(2) else {
            return Err("coding replay lost its tool call".into());
        };
        assert_eq!(tool.as_str(), name, "coding replay changed tool identity");
        assert_eq!(
            super::tool_name("write", call)?.as_str(),
            super::EDIT_TOOL,
            "historical write actions must remain edits"
        );
    }
    Ok(())
}

#[path = "summary_tests.rs"]
mod summary_tests;
