use super::*;
use crate::{AttemptOwner, CompactionContext};

#[tokio::test]
async fn scc_summary_shares_receipt_custody_without_reusing_attempt_ordinals(
) -> Result<(), Box<dyn std::error::Error>> {
    let registry = ModelRegistry::install(catalog("scc-summary"));
    let opener = Arc::new(AttemptOpener::deterministic(
        [
            transcript_script(),
            transcript_script(),
            transcript_script(),
            transcript_script(),
            transcript_script(),
            transcript_script(),
        ],
        route(),
        credential(),
    ));
    let mut harness = harness(
        "ses_scc_summary",
        opener,
        Box::new(RegistryPlan { registry }),
    );
    let mut port = harness.source.compaction_call();
    let (_handle, cancellation) = step_interrupt();
    let context = CompactionContext {
        trigger: grapt_types::CompactionTrigger::ContextOverflow,
        step: harness.step,
        preceding_ordinal: 1,
        generation: HistoryGeneration::new(0),
        cancellation,
        max_attempts: crate::step::MAX_TOTAL_ATTEMPTS,
    };
    let mut summary_planner = RegistryPlan {
        registry: ModelRegistry::install(catalog("scc-summary-plan")),
    };
    let before = summary_planner.plan(harness.step, 1, context.generation)?;
    assert!(port
        .run(context.clone(), before, RecordingOwner::new())
        .await
        .is_err());
    assert_eq!(harness.source.ledger().held(), 0);
    // The first coding attempt was admitted; its stream need not be polled to
    // witness that the separate summary cannot reuse its receipt identity.
    let generation = context.generation;
    let first = harness.source.admit(harness.step, 1, generation).await;
    assert_eq!(harness.source.ledger().held(), 1);
    let summary = run_summary(&mut port, &mut summary_planner, &context, 2).await?;
    assert!(matches!(
        summary.outcome,
        StepOutcome::Ended {
            finish: FinishReason::Stop
        }
    ));
    assert_eq!(harness.source.ledger().held(), 2);
    assert_summary_receipt(&harness, &summary.attempt, 2).await?;
    // The first call committed nothing, so ONE fallback call is admitted, at
    // the next receipt ordinal.
    let fallback = run_summary(&mut port, &mut summary_planner, &context, 3).await?;
    assert_eq!(harness.source.ledger().held(), 3);
    assert_summary_receipt(&harness, &fallback.attempt, 3).await?;
    assert_ne!(fallback.attempt, summary.attempt);
    // The Grapt fallback may need one repair, with its own receipt.
    let repair = run_summary(&mut port, &mut summary_planner, &context, 4).await?;
    assert_eq!(harness.source.ledger().held(), 4);
    // A fourth summary call, the last the compaction may make.
    let fourth = run_summary(&mut port, &mut summary_planner, &context, 5).await?;
    assert_eq!(harness.source.ledger().held(), 5);
    let fifth = summary_planner.plan(harness.step, 6, context.generation)?;
    let refused = port
        .run(context.clone(), fifth, RecordingOwner::new())
        .await
        .err()
        .ok_or("a fifth summary call was admitted")?;
    assert_eq!(refused, "summary call is repeated or names stale history");
    let next = HistoryGeneration::new(1);
    let rebuilt = harness.source.admit(harness.step, 2, next).await;
    assert_eq!(harness.source.ledger().held(), 6);
    assert_rebuilt_receipt(
        &harness,
        [
            &summary.attempt,
            &fallback.attempt,
            &repair.attempt,
            &fourth.attempt,
        ],
    )
    .await?;
    drop(first);
    drop(rebuilt);
    let mut owner = harness.take_owner();
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::Stop,
        })
        .await?;
    assert_eq!(harness.source.ledger().held(), 0);
    assert!(receipt_row(&harness.inbox, &summary.attempt)
        .await
        .is_none());
    Ok(())
}

async fn run_summary(
    port: &mut ProviderCompactionCall,
    planner: &mut RegistryPlan,
    context: &CompactionContext,
    ordinal: u32,
) -> Result<crate::supervisor::AttemptReport, Box<dyn std::error::Error>> {
    let plan = planner.plan(context.step, ordinal, context.generation)?;
    let (_, report) = port
        .run(context.clone(), plan, RecordingOwner::new())
        .await?;
    Ok(report)
}

async fn assert_rebuilt_receipt(
    harness: &Harness,
    [summary, fallback, repair, fourth]: [&PhysicalAttemptId; 4],
) -> Result<(), Box<dyn std::error::Error>> {
    let rebuilt = {
        let entries = harness.source.ledger().lock();
        entries
            .last()
            .ok_or("missing rebuilt custody")?
            .attempt
            .clone()
    };
    // The rebuilt coding attempt follows the last summary receipt.
    assert_summary_receipt(harness, &rebuilt, 6).await?;
    assert_ne!(&rebuilt, summary);
    assert_ne!(&rebuilt, fallback);
    assert_ne!(&rebuilt, repair);
    assert_ne!(&rebuilt, fourth);
    Ok(())
}

async fn assert_summary_receipt(
    harness: &Harness,
    attempt: &PhysicalAttemptId,
    ordinal: u32,
) -> Result<(), Box<dyn std::error::Error>> {
    let attempt = attempt.clone();
    let receipt = harness
        .inbox
        .read_store(move |store| store.attempt_receipt(&attempt, ceiling()))
        .await??
        .ok_or("missing summary receipt")?;
    assert_eq!(receipt.receipt().ordinal().value(), ordinal);
    Ok(())
}

/// A first summary call whose compaction COMMITTED leaves no room for a
/// fallback: the second call is refused.
#[tokio::test]
async fn scc_no_fallback_summary_call_after_a_committed_compaction(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::{
        ArtifactDigest, ArtifactId, ArtifactRef, CompactionDescriptor, CompactionDescriptorParts,
        CompactionId, CompactionSummary, CompactionTrigger, ContextEpoch, ContextWindowId,
        NextRequestRef, RetainedHistory, RetentionPolicyVersion,
    };
    let opener = Arc::new(AttemptOpener::deterministic(
        [
            transcript_script(),
            transcript_script(),
            transcript_script(),
        ],
        route(),
        credential(),
    ));
    let mut harness = harness(
        "ses_scc_committed",
        opener,
        Box::new(RegistryPlan {
            registry: ModelRegistry::install(catalog("scc-committed")),
        }),
    );
    let mut port = harness.source.compaction_call();
    let (_handle, cancellation) = step_interrupt();
    let context = CompactionContext {
        trigger: CompactionTrigger::ContextOverflow,
        step: harness.step,
        preceding_ordinal: 1,
        generation: HistoryGeneration::new(0),
        cancellation,
        max_attempts: crate::step::MAX_TOTAL_ATTEMPTS,
    };
    let mut planner = RegistryPlan {
        registry: ModelRegistry::install(catalog("scc-committed-plan")),
    };
    let first = harness
        .source
        .admit(harness.step, 1, context.generation)
        .await;
    let planned = planner.plan(harness.step, 2, context.generation)?;
    port.run(context.clone(), planned, RecordingOwner::new())
        .await?;
    // The compaction the first call fed commits its descriptor.
    {
        let artifact = ArtifactRef::new(
            ArtifactId::new("scc-committed").ok_or("artifact")?,
            12,
            ArtifactDigest::new("fixture-committed").ok_or("digest")?,
        );
        let descriptor = CompactionDescriptor::new(CompactionDescriptorParts {
            id: CompactionId::new("scc-committed").ok_or("compaction")?,
            source_session: harness.session.clone(),
            source_epoch: ContextEpoch::FIRST,
            target_window: ContextWindowId::new("scc-committed").ok_or("window")?,
            target_epoch: ContextEpoch::new(1),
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
        let event = "evt_scc_committed".parse()?;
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
    }
    let fallback = planner.plan(harness.step, 3, context.generation)?;
    let refused = port
        .run(context.clone(), fallback, RecordingOwner::new())
        .await
        .err()
        .ok_or("a fallback after a committed compaction was admitted")?;
    assert_eq!(refused, "summary call is repeated or names stale history");
    drop(first);
    Ok(())
}
