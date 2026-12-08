//! Admission on the store's writer thread: a caller that stops waiting leaves
//! neither a second receipt nor a stuck summary claim, and an overlapping
//! summary call mints no receipt beside the one that holds the claim, nor
//! one for a Step that ended while it read.
use std::sync::mpsc;

use grapt_session::inbox::{InboxGateway, InboxGatewayOwner};
use grapt_store::commit_executor::CommitExecutor;
use grapt_store::gateway::GatewayConfig;

use super::custody_commit_tests::CommitGate;
use super::*;
use crate::{step_interrupt, CompactionContext};

const WAIT: Duration = Duration::from_secs(10);

struct Threaded {
    session: SessionId,
    gateway: InboxGatewayOwner,
    source: ProviderAttemptSource<Box<dyn AttemptPlan>>,
    step: StepNumber,
    writer: grapt_store::FencedWriter,
}

/// A source on a started writer thread, with `gate` holding a commit when set.
async fn threaded(label: &str, gate: Option<Arc<CommitGate>>) -> Threaded {
    let session: SessionId = match label.parse() {
        Ok(session) => session,
        Err(error) => panic!("session id must parse: {error}"),
    };
    let aggregate = AggregateId::Session(session.clone());
    let mut store = match EventStore::open_in_memory() {
        Ok(store) => store,
        Err(error) => panic!("in-memory store must open: {error}"),
    };
    let writer = match store
        .elect_writer(&aggregate)
        .and_then(|_| store.fencing_token(&aggregate))
    {
        Ok(writer) => writer,
        Err(error) => panic!("the Session writer must elect: {error}"),
    };
    let gateway = match InboxGatewayOwner::start(store, GatewayConfig::default()) {
        Ok(gateway) => gateway,
        Err(error) => panic!("the inbox gateway must start: {error}"),
    };
    if let Some(gate) = gate {
        let installed = gate as Arc<dyn CommitExecutor>;
        if let Err(error) = gateway
            .handle()
            .exclusive(move |inbox| inbox.store_mut().install_commit_executor(installed))
            .await
        {
            panic!("the commit gate must install: {error}");
        }
    }
    let opener = Arc::new(AttemptOpener::deterministic(
        [
            transcript_script(),
            transcript_script(),
            transcript_script(),
        ],
        route(),
        credential(),
    ));
    let Some(step) = StepNumber::new(1) else {
        panic!("Step 1 must be positive")
    };
    let terminal: EventId = match "evt_dropped_admission".parse() {
        Ok(id) => id,
        Err(error) => panic!("event id must parse: {error}"),
    };
    let mut source = ProviderAttemptSource::new(
        opener,
        gateway.handle(),
        Arc::new(SeqAttemptIds(AtomicUsize::new(0))),
        Arc::new(TestClock),
        session.clone(),
        ceiling(),
        Box::new(RegistryPlan {
            registry: ModelRegistry::install(catalog(label)),
        }) as Box<dyn AttemptPlan>,
    );
    source.begin_step(StepTerminalHandoff::new(
        step,
        terminal,
        TestClock.now_ms(),
        writer,
    ));
    Threaded {
        session,
        gateway,
        source,
        step,
        writer,
    }
}

async fn signalled(entered: mpsc::Receiver<()>) {
    match tokio::task::spawn_blocking(move || entered.recv_timeout(WAIT)).await {
        Ok(Ok(())) => {}
        other => panic!("the writer never reached the held point: {other:?}"),
    }
}

async fn receipt_exists(gateway: &InboxGateway, id: &str) -> bool {
    let probe = attempt(id);
    match gateway
        .exclusive(move |inbox| inbox.store().attempt_receipt(&probe, ceiling()))
        .await
    {
        Ok(Ok(record)) => record.is_some(),
        other => panic!("the receipt must be readable: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admission_committed_after_its_caller_dropped_is_never_minted_twice() {
    let (entered, entered_rx) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel(1);
    let gate = Arc::new(CommitGate::holding_first(entered, release_rx));
    let mut threaded = threaded("ses_dropped_reply", Some(gate)).await;
    let step = threaded.step;
    {
        let admission = threaded.source.admit(step, 1, HistoryGeneration::new(0));
        tokio::pin!(admission);
        tokio::select! {
            _ = &mut admission => panic!("the admission answered before its COMMIT"),
            () = signalled(entered_rx) => {}
        }
    }
    let _released = release.send(());

    // The retry must not admit beside the receipt that committed late.
    let _retry = threaded
        .source
        .admit(step, 1, HistoryGeneration::new(0))
        .await;
    let handle = threaded.gateway.handle();
    assert!(receipt_exists(&handle, "pat_u2_1").await);
    assert!(!receipt_exists(&handle, "pat_u2_2").await);
    assert_eq!(threaded.source.ledger().held(), 1);
    if let Err(error) = threaded.gateway.close().await {
        panic!("the gateway must close cleanly: {error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_summary_call_dropped_during_its_history_read_leaves_nothing_claimed() {
    let mut threaded = threaded("ses_dropped_summary", None).await;
    let step = threaded.step;
    let generation = HistoryGeneration::new(0);
    let _first = threaded.source.admit(step, 1, generation).await;
    assert_eq!(
        threaded.source.ledger().held(),
        1,
        "the coding attempt must admit"
    );
    let mut port = threaded.source.compaction_call();
    let (_handle, cancellation) = step_interrupt();
    let context = CompactionContext {
        trigger: grapt_types::CompactionTrigger::ContextOverflow,
        step,
        preceding_ordinal: 1,
        generation,
        cancellation,
        max_attempts: crate::step::MAX_TOTAL_ATTEMPTS,
    };
    let mut planner = RegistryPlan {
        registry: ModelRegistry::install(catalog("ses-dropped-summary-plan")),
    };

    // Hold the writer so the call's history read waits, then stop waiting.
    let (entered, entered_rx) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel::<()>(1);
    let handle = threaded.gateway.handle();
    let blocker = tokio::spawn(async move {
        handle
            .exclusive(move |_| {
                let _entered = entered.send(());
                let _released = release_rx.recv_timeout(WAIT);
            })
            .await
    });
    signalled(entered_rx).await;
    let planned = match planner.plan(step, 2, generation) {
        Ok(planned) => planned,
        Err(error) => panic!("the summary must plan: {error:?}"),
    };
    let dropped = tokio::time::timeout(
        Duration::from_millis(50),
        port.run(context.clone(), planned, RecordingOwner::new()),
    )
    .await;
    assert!(dropped.is_err(), "the call must still be reading history");
    let _released = release.send(());
    if !matches!(blocker.await, Ok(Ok(()))) {
        panic!("the writer hold must end cleanly");
    }

    let planned = match planner.plan(step, 2, generation) {
        Ok(planned) => planned,
        Err(error) => panic!("the summary must plan: {error:?}"),
    };
    let rerun = port.run(context, planned, RecordingOwner::new()).await;
    assert!(
        rerun.is_ok(),
        "a dropped read must not leave the summary binding claimed: {:?}",
        rerun.err()
    );
    if let Err(error) = threaded.gateway.close().await {
        panic!("the gateway must close cleanly: {error}");
    }
}

/// Hold the writer thread until the returned sender releases it.
async fn hold_writer(
    gateway: InboxGateway,
) -> (
    mpsc::SyncSender<()>,
    tokio::task::JoinHandle<Result<(), grapt_store::gateway::GatewayError>>,
) {
    let (entered, entered_rx) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel::<()>(1);
    let blocker = tokio::spawn(async move {
        gateway
            .exclusive(move |_| {
                let _entered = entered.send(());
                let _released = release_rx.recv_timeout(WAIT);
            })
            .await
    });
    signalled(entered_rx).await;
    (release, blocker)
}

/// Commit the compaction descriptor a summary call fed.
async fn commit_descriptor(gateway: &InboxGateway, session: SessionId, step: StepNumber) {
    use grapt_types::{
        ArtifactDigest, ArtifactId, ArtifactRef, CompactionDescriptor, CompactionDescriptorParts,
        CompactionId, CompactionSummary, CompactionTrigger, ContextEpoch, ContextWindowId,
        NextRequestRef, RetainedHistory, RetentionPolicyVersion,
    };
    let committed = gateway
        .exclusive(
            move |inbox| -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                let id = |value: &str| value.to_owned();
                let artifact = ArtifactRef::new(
                    ArtifactId::new(id("overlap")).ok_or("artifact")?,
                    12,
                    ArtifactDigest::new(id("fixture-overlap")).ok_or("digest")?,
                );
                let descriptor = CompactionDescriptor::new(CompactionDescriptorParts {
                    id: CompactionId::new(id("overlap")).ok_or("compaction")?,
                    source_session: session.clone(),
                    source_epoch: ContextEpoch::FIRST,
                    target_window: ContextWindowId::new(id("overlap")).ok_or("window")?,
                    target_epoch: ContextEpoch::new(1),
                    trigger: CompactionTrigger::ContextOverflow,
                    retention_policy: RetentionPolicyVersion::new(id("fixture")).ok_or("policy")?,
                    summary: CompactionSummary::ClientReadable {
                        artifact: artifact.clone(),
                    },
                    retained: RetainedHistory::DeterministicSelection {
                        descriptor: artifact.clone(),
                    },
                    baseline: artifact.clone(),
                    next_request: NextRequestRef::new(step, artifact),
                })
                .map_err(|error| format!("{error:?}"))?;
                let store = inbox.store_mut();
                let writer = store
                    .fencing_token(&AggregateId::Session(session))
                    .map_err(|error| error.to_string())?;
                let event: EventId = "evt_overlap_committed"
                    .parse()
                    .map_err(|_| "event identity")?;
                let tx = store
                    .governed_transaction()
                    .map_err(|error| error.to_string())?;
                grapt_store::compaction::record(
                    &tx,
                    &event,
                    writer,
                    1_724_000_000,
                    grapt_store::compaction::CompactionAttempt::Settled(&descriptor),
                    &mut [],
                )
                .map_err(|error| error.to_string())?;
                tx.commit().map_err(|error| error.to_string())?.discard();
                Ok(())
            },
        )
        .await;
    if !matches!(committed, Ok(Ok(()))) {
        panic!("the descriptor must commit: {committed:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overlapping_summary_call_mints_no_receipt_beside_the_claimed_one() {
    let mut threaded = threaded("ses_overlapping_summary", None).await;
    let step = threaded.step;
    let generation = HistoryGeneration::new(0);
    let _first = threaded.source.admit(step, 1, generation).await;
    let mut early = threaded.source.compaction_call();
    let mut late = threaded.source.compaction_call();
    let (_handle, cancellation) = step_interrupt();
    let context = CompactionContext {
        trigger: grapt_types::CompactionTrigger::ContextOverflow,
        step,
        preceding_ordinal: 1,
        generation,
        cancellation,
        max_attempts: crate::step::MAX_TOTAL_ATTEMPTS,
    };
    let mut planner = RegistryPlan {
        registry: ModelRegistry::install(catalog("ses-overlapping-summary-plan")),
    };
    let mut plan = |ordinal| match planner.plan(step, ordinal, generation) {
        Ok(planned) => planned,
        Err(error) => panic!("the summary must plan: {error:?}"),
    };

    // The early call starts and reads its history before the late call runs.
    let (release, blocker) = hold_writer(threaded.gateway.handle()).await;
    let early_run = early.run(context.clone(), plan(2), RecordingOwner::new());
    tokio::pin!(early_run);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut early_run)
            .await
            .is_err(),
        "the early call must still be reading history"
    );
    let _released = release.send(());
    if !matches!(blocker.await, Ok(Ok(()))) {
        panic!("the writer hold must end cleanly");
    }
    let _late = late
        .run(context.clone(), plan(3), RecordingOwner::new())
        .await;
    commit_descriptor(&threaded.gateway.handle(), threaded.session.clone(), step).await;
    let early = match early_run.await {
        Ok((_, report)) => report.attempt,
        Err(refusal) => panic!("the claimed call must run: {refusal:?}"),
    };

    let handle = threaded.gateway.handle();
    let mut receipts = Vec::new();
    for ordinal in 1..=8 {
        let id = format!("pat_u2_{ordinal}");
        if receipt_exists(&handle, &id).await {
            receipts.push(id);
        }
    }
    assert_eq!(
        receipts,
        vec!["pat_u2_1".to_owned(), early.as_str().to_owned()],
        "only the coding attempt and the claimed summary may hold receipts"
    );
    if let Err(error) = threaded.gateway.close().await {
        panic!("the gateway must close cleanly: {error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_summary_claim_whose_step_ended_during_its_read_is_refused() {
    let mut threaded = threaded("ses_ended_step_summary", None).await;
    let step = threaded.step;
    let generation = HistoryGeneration::new(0);
    let _first = threaded.source.admit(step, 1, generation).await;
    let mut port = threaded.source.compaction_call();
    let (_handle, cancellation) = step_interrupt();
    let context = CompactionContext {
        trigger: grapt_types::CompactionTrigger::ContextOverflow,
        step,
        preceding_ordinal: 1,
        generation,
        cancellation,
        max_attempts: crate::step::MAX_TOTAL_ATTEMPTS,
    };
    let mut planner = RegistryPlan {
        registry: ModelRegistry::install(catalog("ses-ended-step-summary-plan")),
    };
    let planned = match planner.plan(step, 2, generation) {
        Ok(planned) => planned,
        Err(error) => panic!("the summary must plan: {error:?}"),
    };

    let (release, blocker) = hold_writer(threaded.gateway.handle()).await;
    let run = port.run(context, planned, RecordingOwner::new());
    tokio::pin!(run);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut run)
            .await
            .is_err(),
        "the call must still be reading history"
    );
    let Some(next) = StepNumber::new(2) else {
        panic!("Step 2 must be positive")
    };
    let terminal: EventId = match "evt_ended_step_next".parse() {
        Ok(id) => id,
        Err(error) => panic!("event id must parse: {error}"),
    };
    threaded.source.begin_step(StepTerminalHandoff::new(
        next,
        terminal,
        TestClock.now_ms(),
        threaded.writer,
    ));
    let _released = release.send(());
    if !matches!(blocker.await, Ok(Ok(()))) {
        panic!("the writer hold must end cleanly");
    }
    assert!(
        run.await.is_err(),
        "an ended Step's summary call was admitted"
    );

    {
        let binding = compaction::lock(&threaded.source.compaction);
        assert_eq!(
            binding.calls, 0,
            "the ended Step's call counted on the next"
        );
        assert!(
            !binding.running,
            "the ended Step's call holds the next Step"
        );
    }
    let handle = threaded.gateway.handle();
    let mut receipts = Vec::new();
    for ordinal in 1..=8 {
        let id = format!("pat_u2_{ordinal}");
        if receipt_exists(&handle, &id).await {
            receipts.push(id);
        }
    }
    assert_eq!(receipts, vec!["pat_u2_1".to_owned()]);
    if let Err(error) = threaded.gateway.close().await {
        panic!("the gateway must close cleanly: {error}");
    }
}
