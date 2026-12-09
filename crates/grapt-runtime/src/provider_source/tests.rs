//! U2 production-source witnesses: the composed vertical from plan through
//! sealed open, durable reservation, the one supervisor, and receipt
//! settlement inside the Step-terminal commit.
//!
//! Fixture bindings, named per the release: the clean-terminal witness carries
//! the `provider-transcript-reasoning-text-usage-stop` shape; the
//! rate-limit-after-visible-output witness carries `visible-output-no-retry`
//! (one physical call, partial transcript preserved, Step failed typed).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use grapt_provider::deterministic::ScriptBuilder;
use grapt_provider::request::ProviderRequest;
use grapt_provider::{
    AttemptOpener, CodexDeadlines, FinishReason, OpenerCredential,
    PhysicalAttemptAuthoritySnapshot, ProviderFailureClass, Script, TokenUsage,
};
use grapt_session::inbox::{InboxGateway, InboxGatewayOwner};
use grapt_store::gateway::GatewayConfig;
use grapt_store::{AggregateId, AttemptRecordCeiling, EventStore};
use grapt_types::failure_diagnostic::{AdmissionRefusalWord, StepFailureDiagnostic};
use grapt_types::usage::UsageField;
use grapt_types::{
    AccountId, AttemptTerminalReason, BaseModelId, CredentialVersion, EventId, IdAuthority,
    IdToken, InterruptionSource, LostEffect, ModelCatalog, ModelCatalogRecord, ModelCatalogVersion,
    ModelFamilyId, ModelId, ModelRegistry, ModelRouteId, PhysicalAttemptId, PolicyVersion,
    ProviderFailureClass as TerminalClass, ProviderId, ReceiptDisposition, ResolvedModelTarget,
    RoutingRequest, Secret, SessionId, StepNumber, StepTerminalReason, TokenCount,
};

#[path = "test_completion.rs"]
mod completion;
use completion::terminal_rows;
#[path = "test_request_cache.rs"]
mod request_cache_witness;
use request_cache_witness::request_rows;

use super::*;
use crate::application::{Clock, EventIds};
use crate::owner::{DurableFact, RecordingOwner};
use crate::settlement::{StepSettlementContext, StepSettlementOwner};
use crate::step::{step_interrupt, NoCompaction, StepDriver, StepPolicy, StepResult};
use crate::supervisor::{BoxFuture, ToolRunner};
use crate::{StepOutcome, StepReport, ToolOutcome};

const PROVIDER: &str = "openai";
const MODEL: &str = "gpt-5-codex";

fn ids() -> (ProviderId, ModelId) {
    (
        ProviderId::new(PROVIDER).unwrap_or_else(|| panic!("test provider")),
        ModelId::new(MODEL).unwrap_or_else(|| panic!("test model")),
    )
}

fn route() -> ModelRouteId {
    ModelRouteId::new("route_u2_runtime").unwrap_or_else(|| panic!("test route"))
}

fn records() -> Vec<ModelCatalogRecord> {
    let (provider, model) = ids();
    let base = BaseModelId::new(MODEL).unwrap_or_else(|| panic!("test base model"));
    let family = ModelFamilyId::new(PROVIDER).unwrap_or_else(|| panic!("test model family"));
    vec![ModelCatalogRecord::new(provider, model, base, family, None)]
}

fn catalog(version: &str) -> ModelCatalog {
    let version = ModelCatalogVersion::new(version).unwrap_or_else(|| panic!("test version"));
    ModelCatalog::load(version, records()).unwrap_or_else(|| panic!("test catalog"))
}

fn routing() -> RoutingRequest {
    RoutingRequest {
        route: route(),
        account: AccountId::new("acct_u2_runtime").unwrap_or_else(|| panic!("test account")),
        credential_version: CredentialVersion::new("7")
            .unwrap_or_else(|| panic!("test credential version")),
        policy: PolicyVersion::new("policy_u2_runtime").unwrap_or_else(|| panic!("test policy")),
    }
}

fn issue(registry: &ModelRegistry) -> ResolvedModelTarget {
    let (provider, model) = ids();
    registry
        .issue(&provider, &model, None, routing())
        .unwrap_or_else(|refusal| panic!("test issuance: {refusal:?}"))
}

fn authority_of(target: ResolvedModelTarget) -> PhysicalAttemptAuthoritySnapshot {
    let mut builder = PhysicalAttemptAuthoritySnapshot::builder();
    assert!(builder.model(target).is_ok(), "test model authority");
    builder
        .build()
        .unwrap_or_else(|error| panic!("test authority: {error:?}"))
}

fn credential() -> OpenerCredential {
    let routing = routing();
    OpenerCredential::inject(
        routing.account,
        routing.credential_version,
        grapt_provider::CredentialPlacement::BearerAuthorization,
        Secret::new("runtime-token".to_owned()),
    )
    .unwrap_or_else(|error| panic!("test credential: {error}"))
}

#[path = "test_plan.rs"]
mod plan;
use plan::{request_for, RegistryPlan, StalePlan, StructuralRefusalPlan};

#[derive(Debug)]
struct TestClock;
impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        1_724_000_000
    }
}

#[derive(Debug)]
struct RetrogradeClock(AtomicUsize);
impl Clock for RetrogradeClock {
    fn now_ms(&self) -> i64 {
        match self.0.fetch_add(1, Ordering::SeqCst) {
            0 => 1_724_000_000,
            _ => 1_723_999_999,
        }
    }
}

#[derive(Debug)]
struct SettlementClock;
impl Clock for SettlementClock {
    fn now_ms(&self) -> i64 {
        1_724_001_000
    }
}

#[derive(Debug)]
struct TestEventIds;
impl EventIds for TestEventIds {
    fn mint(&self) -> EventId {
        "evt_u2_step_terminal"
            .parse()
            .unwrap_or_else(|error| panic!("test event id: {error}"))
    }
}

#[derive(Debug)]
struct SeqAttemptIds(AtomicUsize);
impl IdAuthority for SeqAttemptIds {
    fn mint(&self) -> IdToken {
        let ordinal = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        IdToken::new(format!("pat_u2_{ordinal}")).unwrap_or_else(|| panic!("test token"))
    }
}

struct NoTools;
impl ToolRunner for NoTools {
    fn run(
        &self,
        _call: grapt_types::ToolCallId,
        _tool: String,
        _input: crate::tool_protocol::BoundedToolInput,
    ) -> BoxFuture<'static, ToolOutcome> {
        panic!("no witness here calls a tool")
    }
}

fn ceiling() -> AttemptRecordCeiling {
    let bound = NonZeroU32::new(512).unwrap_or_else(|| panic!("test ceiling"));
    AttemptRecordCeiling::new(bound)
}

fn attempt(id: &str) -> PhysicalAttemptId {
    PhysicalAttemptId::new(id).unwrap_or_else(|| panic!("test attempt id"))
}

#[tokio::test]
async fn swr_c1_structural_plan_refusal_enters_compaction_before_identity_or_open() {
    let opener = Arc::new(AttemptOpener::deterministic(
        [transcript_script()],
        route(),
        credential(),
    ));
    let mut harness = harness(
        "ses_swr_structural",
        opener,
        Box::new(StructuralRefusalPlan),
    );
    let preparation = harness
        .source
        .admit(harness.step, 1, crate::HistoryGeneration::new(0))
        .await;
    assert_eq!(
        preparation.compaction_required(),
        Some(grapt_types::CompactionTrigger::StructuralBound)
    );
    assert_no_receipt(&harness, "pat_u2_1").await;
    assert_eq!(harness.source.ledger().held(), 0);
}

struct Harness {
    session: SessionId,
    inbox: InboxGateway,
    _inbox_owner: InboxGatewayOwner,
    source: ProviderAttemptSource<Box<dyn AttemptPlan>>,
    owner: Option<StepSettlementOwner<RecordingOwner>>,
    step: StepNumber,
    writer: grapt_store::FencedWriter,
}

impl Harness {
    fn take_owner(&mut self) -> StepSettlementOwner<RecordingOwner> {
        self.owner
            .take()
            .unwrap_or_else(|| panic!("test owner already taken"))
    }

    fn into_recorder(mut self) -> RecordingOwner {
        self.take_owner().into_inner()
    }
}

fn harness(label: &str, opener: Arc<AttemptOpener>, planner: Box<dyn AttemptPlan>) -> Harness {
    harness_clocked(label, opener, planner, Arc::new(TestClock))
}

fn harness_clocked(
    label: &str,
    opener: Arc<AttemptOpener>,
    planner: Box<dyn AttemptPlan>,
    clock: Arc<dyn Clock>,
) -> Harness {
    harness_owned(label, opener, planner, clock, RecordingOwner::new())
}

fn harness_owned(
    label: &str,
    opener: Arc<AttemptOpener>,
    planner: Box<dyn AttemptPlan>,
    clock: Arc<dyn Clock>,
    recorder: RecordingOwner,
) -> Harness {
    let session: SessionId = label
        .parse()
        .unwrap_or_else(|error| panic!("test session id: {error}"));
    let aggregate = AggregateId::Session(session.clone());
    let mut store =
        EventStore::open_in_memory().unwrap_or_else(|error| panic!("test store: {error}"));
    store
        .elect_writer(&aggregate)
        .unwrap_or_else(|error| panic!("test election: {error}"));
    let writer = store
        .fencing_token(&aggregate)
        .unwrap_or_else(|error| panic!("test writer: {error}"));
    let inbox_owner = InboxGatewayOwner::start(store, GatewayConfig::default())
        .unwrap_or_else(|error| panic!("inbox must initialise: {error}"));
    let inbox = inbox_owner.handle();
    let step = StepNumber::new(1).unwrap_or_else(|| panic!("test step"));
    let terminal_event = TestEventIds.mint();
    let created_ms = TestClock.now_ms();
    let context = StepSettlementContext::new(
        session.clone(),
        step,
        terminal_event.clone(),
        created_ms,
        writer,
        Arc::new(TestEventIds),
        Arc::new(SettlementClock),
    );
    let mut source = ProviderAttemptSource::new(
        opener,
        inbox.clone(),
        Arc::new(SeqAttemptIds(AtomicUsize::new(0))),
        clock,
        session.clone(),
        ceiling(),
        planner,
    );
    source.begin_step(StepTerminalHandoff::new(
        step,
        terminal_event,
        created_ms,
        writer,
    ));
    let owner = StepSettlementOwner::new(recorder, inbox.clone(), context)
        .with_receipts(source.receipt_settlement());
    Harness {
        session,
        inbox,
        _inbox_owner: inbox_owner,
        source,
        owner: Some(owner),
        step,
        writer,
    }
}

/// The live inbox writer runs outside Tokio. Hold paused time still while it
/// works so that only the test advances a retry timer.
fn hold_paused_clock() -> std::sync::mpsc::SyncSender<std::convert::Infallible> {
    let (release, held) = std::sync::mpsc::sync_channel(0);
    tokio::task::spawn_blocking(move || {
        // A broken test still gets its Tokio deadline after this wall bound.
        let _ = held.recv_timeout(Duration::from_secs(10));
    });
    release
}

fn policy(base_backoff: Duration) -> StepPolicy {
    let version =
        PolicyVersion::new("policy_u2_witness").unwrap_or_else(|| panic!("test policy version"));
    StepPolicy::new(version, 5, base_backoff, 1, Duration::from_secs(30))
        .unwrap_or_else(|error| panic!("test policy: {error}"))
}

async fn receipt_row(
    inbox: &InboxGateway,
    attempt_id: &PhysicalAttemptId,
) -> Option<ReceiptDisposition> {
    let attempt_id = attempt_id.clone();
    inbox
        .read_store(move |store| store.attempt_receipt(&attempt_id, ceiling()))
        .await
        .unwrap_or_else(|error| panic!("receipt reader must open: {error}"))
        .unwrap_or_else(|error| panic!("receipt read must succeed: {error}"))
        .map(|record| record.receipt().disposition())
}

async fn assert_no_receipt(harness: &Harness, id: &str) {
    assert_eq!(
        receipt_row(&harness.inbox, &attempt(id)).await,
        None,
        "{id}"
    );
}

fn committed_text(facts: &[DurableFact]) -> String {
    facts
        .iter()
        .filter_map(|fact| {
            let DurableFact::Fragment { fragment } = fact else {
                return None;
            };
            match &**fragment {
                AttemptFragment::TextDelta { text, .. } => Some(text.as_str()),
                _ => None,
            }
        })
        .collect()
}

fn transcript_script() -> Script {
    let reported = |value| {
        UsageField::reported(
            TokenCount::new(value).unwrap_or_else(|error| panic!("test tokens: {error}")),
        )
    };
    ScriptBuilder::new()
        .reasoning(&["thinking"])
        .text(&["Hel", "lo"])
        .usage(TokenUsage::new(
            reported(11),
            reported(11),
            reported(2),
            reported(1),
            UsageField::ABSENT,
            UsageField::ABSENT,
            reported(13),
        ))
        .finish(FinishReason::Stop, None)
}

async fn run(harness: Harness, policy: StepPolicy) -> (Harness, StepReport) {
    let (_handle, cancellation) = step_interrupt();
    run_with(harness, policy, cancellation).await
}

async fn run_with(
    mut harness: Harness,
    policy: StepPolicy,
    cancellation: crate::Cancellation,
) -> (Harness, StepReport) {
    let owner = harness.take_owner();
    let mut history = NoCompaction;
    let (owner, report) = StepDriver::run(
        harness.step,
        policy,
        &mut harness.source,
        &mut history,
        Arc::new(NoTools),
        owner,
        cancellation,
    )
    .await;
    harness.owner = Some(owner);
    (harness, report)
}

#[tokio::test]
async fn prepare_without_a_terminal_handoff_fails_closed() {
    let registry = ModelRegistry::install(catalog("u2-rt-nohandoff"));
    let opener = Arc::new(AttemptOpener::deterministic(
        [transcript_script()],
        route(),
        credential(),
    ));
    let mut harness = harness(
        "ses_u2_nohandoff",
        opener,
        Box::new(RegistryPlan { registry }),
    );
    harness.source.begin_step(StepTerminalHandoff::new(
        StepNumber::new(9).unwrap_or_else(|| panic!("test step")),
        "evt_u2_wrong_step"
            .parse()
            .unwrap_or_else(|error| panic!("test event id: {error}")),
        0,
        harness.writer,
    ));
    let (harness, report) = run(harness, policy(Duration::from_millis(5))).await;

    assert!(matches!(report.result, StepResult::AdmissionRefused { .. }));
    assert_no_receipt(&harness, "pat_u2_1").await;
    assert_eq!(harness.source.ledger().held(), 0);
    assert_eq!(
        terminal_rows(&harness.inbox, &harness.session, "session.step.failed.3").await,
        1
    );
}

#[tokio::test]
async fn prepare_reserves_and_the_step_ended_commit_settles_and_releases() {
    let registry = ModelRegistry::install(catalog("u2-rt-reserve"));
    let opener = Arc::new(AttemptOpener::deterministic(
        [transcript_script()],
        route(),
        credential(),
    ));
    let mut harness = harness(
        "ses_u2_reserve",
        opener,
        Box::new(RegistryPlan { registry }),
    );

    let preparation = harness
        .source
        .admit(harness.step, 1, crate::HistoryGeneration::new(0))
        .await;
    assert!(format!("{preparation:?}").contains("pat_u2_1"));
    match receipt_row(&harness.inbox, &attempt("pat_u2_1")).await {
        Some(ReceiptDisposition::Lost(LostEffect::Ambiguous { .. })) => {}
        other => panic!("a reserved+permitted receipt must read as ambiguous-if-lost: {other:?}"),
    }
    assert_eq!(harness.source.ledger().held(), 1);
    assert_eq!(
        request_rows(&harness.inbox, &harness.session).await,
        1,
        "request fingerprint must be durable before the unopened reader can send"
    );

    let fact = DurableFact::StepEnded {
        finish: FinishReason::Stop,
    };
    let mut owner = harness.take_owner();
    if let Err(error) = crate::AttemptOwner::commit(&mut owner, fact).await {
        panic!("the terminal must commit: {error}");
    }
    assert_no_receipt(&harness, "pat_u2_1").await;
    assert_eq!(harness.source.ledger().held(), 0);
}

#[tokio::test]
async fn a_clean_transcript_settles_receipt_and_custody_at_the_step_ended_commit() {
    let registry = ModelRegistry::install(catalog("u2-rt-clean"));
    let opener = Arc::new(AttemptOpener::deterministic(
        [transcript_script()],
        route(),
        credential(),
    ));
    let harness = harness("ses_u2_clean", opener, Box::new(RegistryPlan { registry }));
    let (harness, report) = run(harness, policy(Duration::from_millis(5))).await;

    assert!(
        matches!(
            report.result,
            StepResult::Ended {
                finish: FinishReason::Stop
            }
        ),
        "{report:?}"
    );
    assert_eq!(report.receipts.len(), 1, "one physical attempt");
    assert_eq!(
        terminal_rows(&harness.inbox, &harness.session, "session.step.ended.3").await,
        1
    );
    assert_no_receipt(&harness, "pat_u2_1").await;
    assert_eq!(harness.source.ledger().held(), 0);

    let inner = harness.into_recorder();
    let committed = &inner.committed;
    assert!(committed.iter().any(|fact| matches!(
        fact,
        DurableFact::Fragment { fragment }
            if matches!(**fragment, grapt_provider::AttemptFragment::ReasoningDelta { .. })
    )));
    assert!(committed.iter().any(|fact| matches!(
        fact,
        DurableFact::Fragment { fragment }
            if matches!(**fragment, grapt_provider::AttemptFragment::Usage { .. })
    )));
    assert_eq!(committed_text(committed), "Hello");
}

#[tokio::test]
async fn visible_output_then_rate_limit_fails_without_a_second_provider_call() {
    let registry = ModelRegistry::install(catalog("u2-rt-noretry"));
    let visible_then_limit = ScriptBuilder::new().text(&["partial visible answer"]).fail(
        ProviderFailureClass::RateLimit {
            retry_after: Some(Duration::from_secs(1)),
        },
        None,
        "Rate limited",
    );
    let opener = Arc::new(AttemptOpener::deterministic(
        [visible_then_limit, transcript_script()],
        route(),
        credential(),
    ));
    let harness = harness(
        "ses_u2_noretry",
        Arc::clone(&opener),
        Box::new(RegistryPlan { registry }),
    );
    let (harness, report) = run(harness, policy(Duration::from_millis(5))).await;

    match &report.result {
        StepResult::Failed { failure } => {
            assert!(
                matches!(
                    failure.reason(),
                    StepTerminalReason::ProviderFailure {
                        class: TerminalClass::RateLimit
                    }
                ),
                "{:?}",
                failure.reason()
            );
        }
        other => panic!("visible output then rate limit must fail the Step: {other:?}"),
    }
    assert_eq!(report.receipts.len(), 1, "exactly one physical attempt");
    assert_eq!(
        terminal_rows(&harness.inbox, &harness.session, "session.step.failed.3").await,
        1
    );
    assert_no_receipt(&harness, "pat_u2_1").await;
    assert_eq!(harness.source.ledger().held(), 0);

    let inner = harness.into_recorder();
    assert_eq!(committed_text(&inner.committed), "partial visible answer");

    let fresh_registry = ModelRegistry::install(catalog("u2-rt-noretry-b"));
    let authority = authority_of(issue(&fresh_registry));
    let request = request_for(&authority);
    if let Err(error) = opener.open(
        attempt("pat_u2_probe"),
        authority,
        ProviderRequest::ChatGptCodex(request),
    ) {
        panic!("the second script must still be available: {error:?}");
    }
}

#[tokio::test]
async fn a_pre_output_retry_settles_both_receipts_at_the_one_step_terminal() {
    let registry = ModelRegistry::install(catalog("u2-rt-retry"));
    let failing = ScriptBuilder::new().fail(
        ProviderFailureClass::ProviderInternal { retry_after: None },
        None,
        "provider internal",
    );
    let opener = Arc::new(AttemptOpener::deterministic(
        [failing, transcript_script()],
        route(),
        credential(),
    ));
    let harness = harness("ses_u2_retry", opener, Box::new(RegistryPlan { registry }));
    let (harness, report) = run(harness, policy(Duration::from_millis(2))).await;

    assert!(matches!(
        report.result,
        StepResult::Ended {
            finish: FinishReason::Stop
        }
    ));
    assert_eq!(report.receipts.len(), 2, "one retry, two physical attempts");
    assert_eq!(
        terminal_rows(&harness.inbox, &harness.session, "session.step.ended.3").await,
        1,
        "however many attempts, ONE Step terminal"
    );
    assert_no_receipt(&harness, "pat_u2_1").await;
    assert_no_receipt(&harness, "pat_u2_2").await;
    assert_eq!(harness.source.ledger().held(), 0);
}

// Interrupt after the driver has entered the actual backoff.
#[tokio::test(start_paused = true)]
async fn an_interrupt_during_backoff_settles_the_reserved_receipt_truthfully() {
    let _clock = hold_paused_clock();
    let (plan, _, ready) = retry_feedback_tests::notice_plan("u2-rt-interrupt");
    let failing = ScriptBuilder::new().fail(
        ProviderFailureClass::ProviderInternal { retry_after: None },
        None,
        "provider internal",
    );
    let opener = Arc::new(AttemptOpener::deterministic(
        [failing, transcript_script()],
        route(),
        credential(),
    ));
    let harness = harness("ses_u2_interrupt", opener, plan);
    let (handle, cancellation) = step_interrupt();
    let stopping = async {
        ready.notified().await;
        tokio::time::advance(Duration::from_millis(50)).await;
        handle.interrupt();
    };
    let ((harness, report), ()) = tokio::join!(
        run_with(harness, policy(Duration::from_secs(30)), cancellation),
        stopping
    );

    match &report.result {
        StepResult::Failed { failure } => assert!(
            matches!(
                failure.reason(),
                StepTerminalReason::Interrupted {
                    by: InterruptionSource::User
                }
            ),
            "{:?}",
            failure.reason()
        ),
        other => panic!("an interrupt during backoff must fail as interrupted: {other:?}"),
    }
    assert_eq!(
        report.receipts.len(),
        1,
        "the interrupt buys no second call"
    );
    assert_eq!(
        terminal_rows(&harness.inbox, &harness.session, "session.step.failed.3").await,
        1
    );
    assert_no_receipt(&harness, "pat_u2_1").await;
    assert_eq!(harness.source.ledger().held(), 0);
}

#[tokio::test]
async fn a_cloudflare_projection_refusal_keeps_its_cause_through_admission(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_provider::request::{OpenAiResponsesRequest, ProtocolFamily};
    use grapt_provider::{AttemptOpenRefusal, CodexError, RequestEncodingError};
    use grapt_types::cloudflare::{
        CloudflareAccountId, CloudflareGatewayId, CloudflareGatewayScope, CloudflareModelError,
        CloudflareProviderId,
    };
    use std::error::Error;

    struct GatewayPlan(ModelRegistry);
    impl AttemptPlan for GatewayPlan {
        fn plan(
            &mut self,
            _step: StepNumber,
            _ordinal: u32,
            _generation: HistoryGeneration,
        ) -> Result<PlannedAttempt, PlanRefusal> {
            let authority = authority_of(issue(&self.0));
            let request = OpenAiResponsesRequest {
                model: authority.model().model_ref().clone(),
                input: request_for(&authority).input,
                prompt_cache_key: None,
                max_output_tokens: None,
                tools: Vec::new(),
                web_search: None,
                tool_choice: None,
            };
            Ok(PlannedAttempt {
                operation_mail: None,
                context: None,
                authority,
                request: ProviderRequest::OpenAiResponses(request),
            })
        }
    }

    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let scope = CloudflareGatewayScope::new(
        CloudflareAccountId::try_from("a".repeat(32))?,
        CloudflareGatewayId::try_from("fixture-gateway".to_owned())?,
        CloudflareProviderId::Openai,
    );
    let base = format!("http://{}{}", listener.local_addr()?, scope.api_path());
    let routing = routing();
    let credential = OpenerCredential::inject(
        routing.account,
        routing.credential_version,
        grapt_provider::CredentialPlacement::CloudflareGateway,
        Secret::new("fixture-gateway-token".to_owned()),
    )?
    .bind_cloudflare(scope.clone())?;
    let opener = Arc::new(AttemptOpener::route(
        ProtocolFamily::OpenAiResponses,
        CodexDeadlines::new(Duration::from_secs(1), Duration::from_secs(1))?,
        grapt_provider::CodexLimits::new(std::num::NonZeroUsize::MIN),
        grapt_provider::EndpointConfig::new()
            .with_configured_profile(&base)
            .with_cloudflare(scope),
        route(),
        "grapt-fixture",
        credential,
    )?);
    // The issued model has no gateway provider prefix, so route projection fails.
    let registry = ModelRegistry::install(catalog("gateway-projection"));
    let harness = harness(
        "ses_u2_gateway_projection",
        opener,
        Box::new(GatewayPlan(registry)),
    );
    let (harness, report) = run(harness, policy(Duration::from_millis(1))).await;
    let refusal = match &report.result {
        StepResult::AdmissionRefused { refusal, .. } => refusal,
        other => panic!("expected projection refusal: {other:?}"),
    };
    assert_eq!(
        refusal.admission_diagnostic(),
        StepFailureDiagnostic::admission_refused(AdmissionRefusalWord::OpenRefused, None)
    );
    assert_eq!(
        refusal.to_string(),
        "the provider opener refused: staging refused: the request could not be serialized: the model does not belong to the selected Cloudflare provider"
    );
    let mut causes = std::iter::successors(refusal.source(), |&cause| cause.source());
    assert!(causes
        .next()
        .is_some_and(|cause| cause.is::<AttemptOpenRefusal>()));
    assert!(causes.next().is_some_and(|cause| cause.is::<CodexError>()));
    assert!(causes
        .next()
        .is_some_and(|cause| cause.is::<RequestEncodingError>()));
    assert_eq!(
        causes
            .next()
            .and_then(|cause| cause.downcast_ref::<CloudflareModelError>()),
        Some(&CloudflareModelError::OutsideProvider)
    );
    assert_no_receipt(&harness, "pat_u2_1").await;
    assert_eq!(
        listener.accept().err().map(|error| error.kind()),
        Some(std::io::ErrorKind::WouldBlock)
    );
    Ok(())
}

#[tokio::test]
async fn a_stale_issuance_refuses_with_zero_durable_attempt_rows() {
    let mut registry = ModelRegistry::install(catalog("u2-rt-stale"));
    let authority = authority_of(issue(&registry));
    let version =
        ModelCatalogVersion::new("u2-rt-stale-2").unwrap_or_else(|| panic!("test version"));
    assert!(
        registry.supersede(version, records()).is_some(),
        "successor catalog"
    );
    let opener = Arc::new(AttemptOpener::deterministic(
        [transcript_script()],
        route(),
        credential(),
    ));
    let harness = harness(
        "ses_u2_stale",
        opener,
        Box::new(StalePlan {
            authority: Some(authority),
        }),
    );
    let (harness, report) = run(harness, policy(Duration::from_millis(5))).await;

    let refusal = match &report.result {
        StepResult::AdmissionRefused { refusal, .. } => refusal,
        other => panic!("a stale issuance must refuse admission: {other:?}"),
    };
    assert_eq!(
        refusal.admission_diagnostic(),
        StepFailureDiagnostic::admission_refused(AdmissionRefusalWord::OpenRefused, None)
    );
    assert_eq!(
        receipt_row(&harness.inbox, &attempt("pat_u2_1")).await,
        None,
        "a refused open must leave no durable receipt"
    );
    assert_eq!(harness.source.ledger().held(), 0);
    assert_eq!(
        terminal_rows(&harness.inbox, &harness.session, "session.step.failed.3").await,
        1
    );
}

#[tokio::test]
async fn a_permit_refusal_after_reserve_leaves_no_receipt_and_no_provider_call() {
    let registry = ModelRegistry::install(catalog("u2-rt-permitrefused"));
    let opener = Arc::new(AttemptOpener::deterministic(
        [transcript_script()],
        route(),
        credential(),
    ));
    let harness = harness_clocked(
        "ses_u2_permitrefused",
        opener,
        Box::new(RegistryPlan { registry }),
        Arc::new(RetrogradeClock(AtomicUsize::new(0))),
    );
    let (harness, report) = run(harness, policy(Duration::from_millis(5))).await;

    match &report.result {
        StepResult::AdmissionRefused { refusal, .. } => match refusal {
            AttemptAdmissionRefusal::StoreFailure(_) => {
                let cause = std::error::Error::source(refusal)
                    .and_then(std::error::Error::source)
                    .and_then(|cause| cause.downcast_ref::<reservation::ReservationWriteError>());
                assert!(
                    matches!(cause, Some(reservation::ReservationWriteError::Permit(_))),
                    "the SECOND phase must be the refusing one: {refusal}"
                );
            }
            other => panic!("a refused permit must refuse admission at the store: {other:?}"),
        },
        other => panic!("a refused permit must refuse admission: {other:?}"),
    }
    assert_eq!(
        receipt_row(&harness.inbox, &attempt("pat_u2_1")).await,
        None,
        "a refused permit must leave no durable receipt behind"
    );
    assert!(
        report.receipts.is_empty(),
        "a refused permit must make zero provider calls: {:?}",
        report.receipts
    );
    assert_eq!(harness.source.ledger().held(), 0);
    assert_eq!(
        request_rows(&harness.inbox, &harness.session).await,
        0,
        "permit refusal must roll request diagnostics back with the receipt"
    );
    assert_eq!(
        terminal_rows(&harness.inbox, &harness.session, "session.step.failed.3").await,
        1
    );
}

/// U2-ETA-R1-F1: the first inner fragment MUST open the attempt, and a later
/// `AttemptOpened` reaches `StreamValidator` to fail as `AlreadyOpened`.
#[tokio::test]
async fn a_stream_that_does_not_open_first_is_refused_and_a_reopening_is_not_swallowed() {
    // Case 1: content where the opening marker belongs.
    let registry = ModelRegistry::install(catalog("u2-rt-unopened"));
    let opener = Arc::new(AttemptOpener::deterministic(
        [ScriptBuilder::unopened()
            .text(&["orphaned content"])
            .finish(FinishReason::Stop, None)],
        route(),
        credential(),
    ));
    let first = harness(
        "ses_u2_unopened",
        opener,
        Box::new(RegistryPlan { registry }),
    );
    let (first, report) = run(first, policy(Duration::from_millis(5))).await;

    match &report.result {
        StepResult::Failed { failure } => assert!(
            matches!(
                failure.reason(),
                StepTerminalReason::ProviderFailure {
                    class: TerminalClass::InvalidProviderOutput
                }
            ),
            "{:?}",
            failure.reason()
        ),
        other => panic!("a stream that never opened must fail the Step: {other:?}"),
    }
    assert_eq!(report.receipts.len(), 1, "exactly one physical attempt");
    assert_eq!(
        terminal_rows(&first.inbox, &first.session, "session.step.failed.3").await,
        1
    );
    assert_eq!(receipt_row(&first.inbox, &attempt("pat_u2_1")).await, None);
    assert_eq!(first.source.ledger().held(), 0, "custody released");
    let inner = first.into_recorder();
    assert!(
        !inner.committed.iter().any(|fact| matches!(
            fact,
            DurableFact::Fragment { fragment }
                if matches!(**fragment, AttemptFragment::TextDelta { .. })
        )),
        "a stream that never opened must commit no content"
    );

    // Case 2: a valid opening, content, then a SECOND opening.
    let reopened = ModelRegistry::install(catalog("u2-rt-reopened"));
    let opener = Arc::new(AttemptOpener::deterministic(
        [ScriptBuilder::new()
            .text(&["visible before the second open"])
            .raw(AttemptFragment::AttemptOpened)
            .finish(FinishReason::Stop, None)],
        route(),
        credential(),
    ));
    let second = harness(
        "ses_u2_reopened",
        opener,
        Box::new(RegistryPlan { registry: reopened }),
    );
    let (second, report) = run(second, policy(Duration::from_millis(5))).await;

    match &report.result {
        StepResult::Failed { failure } => {
            assert!(
                matches!(
                    failure.reason(),
                    StepTerminalReason::ProviderFailure {
                        class: TerminalClass::InvalidProviderOutput
                    }
                ),
                "{:?}",
                failure.reason()
            );
            assert!(
                failure.detail().as_str().contains("opened twice"),
                "the duplicate must be refused AS AlreadyOpened: {:?}",
                failure.detail().as_str()
            );
        }
        other => panic!("a reopened stream must fail the Step: {other:?}"),
    }
    assert_eq!(report.receipts.len(), 1, "exactly one physical attempt");
    assert_eq!(
        terminal_rows(&second.inbox, &second.session, "session.step.failed.3").await,
        1
    );
    assert_eq!(receipt_row(&second.inbox, &attempt("pat_u2_1")).await, None);
    assert_eq!(second.source.ledger().held(), 0, "custody released");
}

/// U2-ETA-R1-F2: a failure arriving BEFORE any stream fragment keeps its own
/// class, so retry eligibility survives. Driven over the REAL staged-Codex
/// path, because a script never reaches `CodexOpen::Failed` and would mask it.
#[tokio::test]
async fn a_pre_stream_transport_failure_keeps_its_class_and_still_retries(
) -> Result<(), Box<dyn std::error::Error>> {
    let registry = ModelRegistry::install(catalog("u2-rt-prestream"));
    let timeout = Duration::from_millis(50);
    let deadlines = CodexDeadlines::new(timeout, timeout)?;
    let limits =
        grapt_provider::CodexLimits::new(std::num::NonZeroUsize::new(4).ok_or("test capacity")?);
    // Hold the loopback port without accepting, so the real send times out.
    let blackhole = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = blackhole.local_addr()?;
    let opener = Arc::new(AttemptOpener::codex(
        deadlines,
        limits,
        &format!("https://{address}"),
        route(),
        "grapt-u2-prestream",
        credential(),
    )?);
    let harness = harness(
        "ses_u2_prestream",
        opener,
        Box::new(RegistryPlan { registry }),
    );
    let (harness, report) = run(harness, policy(Duration::from_millis(1))).await;

    // Every ATTEMPT carries the adapter's own class. The STEP terminal is the
    // policy limit, because a retryable class is retried until the bound —
    // which is itself the proof that eligibility survived: a synthesized
    // InvalidProviderOutput is terminal and would have stopped at one attempt.
    for receipt in &report.receipts {
        match &receipt.outcome {
            StepOutcome::Failed { failure } => assert!(
                matches!(
                    failure.reason(),
                    AttemptTerminalReason::ProviderFailure {
                        class: TerminalClass::Transport
                    }
                ),
                "the adapter's OWN class must survive the opening law: {:?}",
                failure.reason()
            ),
            other => panic!("each pre-stream attempt must fail typed: {other:?}"),
        }
    }
    assert_eq!(
        report.receipts.len(),
        5,
        "a retryable class exhausts the governed attempt bound"
    );
    match &report.result {
        StepResult::Failed { failure } => assert!(
            matches!(
                failure.reason(),
                StepTerminalReason::PolicyLimit { policy }
                    if policy.as_str() == "policy_u2_witness"
            ),
            "{:?}",
            failure.reason()
        ),
        other => panic!("the exhausted Step must fail: {other:?}"),
    }
    assert_eq!(
        terminal_rows(&harness.inbox, &harness.session, "session.step.failed.3").await,
        1
    );
    for receipt in &report.receipts {
        assert_eq!(
            receipt_row(&harness.inbox, &receipt.attempt).await,
            None,
            "every reserved receipt settles at the one terminal"
        );
    }
    assert_eq!(harness.source.ledger().held(), 0, "custody released");
    drop(blackhole);
    Ok(())
}

#[path = "compaction_tests.rs"]
mod compaction_tests;

#[path = "context_identity_tests.rs"]
mod context_identity_tests;

#[path = "compaction_budget_tests.rs"]
mod compaction_budget_tests;

#[path = "context_preparation_tests.rs"]
mod context_preparation_tests;

#[path = "retry_visibility_tests.rs"]
mod retry_visibility_tests;

#[path = "retry_feedback_tests.rs"]
mod retry_feedback_tests;

#[path = "capacity_tests.rs"]
mod capacity_tests;

#[path = "capacity_wire.rs"]
mod capacity_wire;

#[path = "custody_commit_tests.rs"]
mod custody_commit_tests;

#[path = "dropped_admission_tests.rs"]
mod dropped_admission_tests;
