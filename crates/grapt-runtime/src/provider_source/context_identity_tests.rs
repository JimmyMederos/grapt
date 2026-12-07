use super::*;
use grapt_types::{
    ArtifactDigest, ArtifactId, ArtifactRef, CompactionDescriptor, CompactionDescriptorParts,
    CompactionId, CompactionSummary, CompactionTrigger, ContextEpoch, ContextWindowId,
    NextRequestRef, RequestContextIdentity, RetainedHistory, RetentionPolicyVersion,
};

struct WindowedPlan {
    planner: RegistryPlan,
    context: RequestContextIdentity,
}
impl AttemptPlan for WindowedPlan {
    fn plan(
        &mut self,
        step: StepNumber,
        ordinal: u32,
        generation: HistoryGeneration,
    ) -> Result<PlannedAttempt, PlanRefusal> {
        let mut planned = self.planner.plan(step, ordinal, generation)?;
        planned.context = Some(self.context.clone());
        Ok(planned)
    }
}

#[tokio::test]
async fn scc_request_context_joins_receipt_atomically_and_rejects_stale_windows(
) -> Result<(), Box<dyn std::error::Error>> {
    for mode in ["matching", "missing", "wrong-epoch"] {
        assert_context_admission(mode).await?;
    }
    Ok(())
}

async fn assert_context_admission(mode: &str) -> Result<(), Box<dyn std::error::Error>> {
    let context = RequestContextIdentity {
        window: ContextWindowId::new("scc-window").ok_or("window")?,
        epoch: ContextEpoch::new(1),
        descriptor: "evt_scc_descriptor".parse()?,
    };
    let planner = WindowedPlan {
        planner: RegistryPlan {
            registry: ModelRegistry::install(catalog("scc-context")),
        },
        context: context.clone(),
    };
    let opener = Arc::new(AttemptOpener::deterministic(
        [transcript_script()],
        route(),
        credential(),
    ));
    let mut harness = harness("ses_scc_context", opener, Box::new(planner));
    if mode != "missing" {
        write_context_descriptor(&harness, &context, mode == "wrong-epoch").await?;
    }
    let (finished, report) = run(harness, policy(Duration::ZERO)).await;
    harness = finished;
    let values = harness
        .inbox
        .read_store(|store| {
            let mut statement = store
                .connection()
                .prepare("SELECT data FROM event WHERE type='session.request.context.1'")?;
            let values = statement.query_map([], |row| row.get::<_, String>(0))?;
            values.collect::<Result<Vec<_>, _>>()
        })
        .await??;
    let rows = values
        .iter()
        .map(|value| serde_json::from_str(value))
        .collect::<Result<Vec<_>, _>>()?;
    if mode == "matching" {
        assert_eq!(rows.len(), 1);
        let (observed, attempt, step) = grapt_store::event::request_context::decode(&rows[0])?;
        assert_eq!(observed, context);
        assert_eq!(step, harness.step);
        assert!(matches!(report.result, StepResult::Ended { .. }));
        assert_eq!(report.receipts.len(), 1);
        assert_eq!(report.receipts[0].attempt, attempt);
        assert!(
            harness
                .inbox
                .read_store(move |store| store.attempt_receipt(&attempt, ceiling()))
                .await??
                .is_none(),
            "successful Step settlement releases its transient receipt"
        );
    } else {
        assert!(matches!(report.result, StepResult::AdmissionRefused { .. }));
        assert!(
            rows.is_empty(),
            "refused receipt must not leave a context fact"
        );
        assert!(harness
            .inbox
            .read_store(|store| store.attempt_receipt(&attempt("pat_u2_1"), ceiling()))
            .await??
            .is_none());
    }
    assert_eq!(harness.source.ledger().held(), 0);
    Ok(())
}

async fn write_context_descriptor(
    harness: &Harness,
    context: &RequestContextIdentity,
    wrong_epoch: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let artifact = ArtifactRef::new(
        ArtifactId::new("scc-reference").ok_or("artifact")?,
        12,
        ArtifactDigest::new("fixture-reference").ok_or("digest")?,
    );
    let descriptor = CompactionDescriptor::new(CompactionDescriptorParts {
        id: CompactionId::new("scc-compaction").ok_or("compaction")?,
        source_session: harness.session.clone(),
        source_epoch: ContextEpoch::FIRST,
        target_window: context.window.clone(),
        target_epoch: ContextEpoch::new(if wrong_epoch { 2 } else { 1 }),
        trigger: CompactionTrigger::ContextOverflow,
        retention_policy: RetentionPolicyVersion::new("fixture").ok_or("policy")?,
        summary: CompactionSummary::ClientReadable {
            artifact: artifact.clone(),
        },
        retained: RetainedHistory::DeterministicSelection {
            descriptor: artifact.clone(),
        },
        baseline: artifact.clone(),
        next_request: NextRequestRef::new(harness.step, artifact),
    })
    .map_err(|error| format!("{error:?}"))?;
    let event = context.descriptor.clone();
    let writer = harness.writer;
    harness
        .inbox
        .write_full(move |tx| {
            grapt_store::compaction::record(
                tx,
                &event,
                writer,
                1_724_000_000,
                grapt_store::compaction::CompactionAttempt::Settled(&descriptor),
                &mut [],
            )
        })
        .await?
        .notices
        .discard();
    Ok(())
}
