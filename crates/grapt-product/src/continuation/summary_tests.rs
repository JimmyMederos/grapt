use super::*;

pub(super) fn commit_selection(
    fixture: &Fixture,
    selected: &crate::continuation::summarization::SummaryPreparation,
    compaction: grapt_types::CompactionId,
) -> Result<(), String> {
    commit_selection_with_policy(
        fixture,
        selected,
        compaction,
        crate::continuation::retained::RETENTION_POLICY,
    )
}

pub(super) fn commit_selection_with_policy(
    fixture: &Fixture,
    selected: &crate::continuation::summarization::SummaryPreparation,
    compaction: grapt_types::CompactionId,
    policy: &str,
) -> Result<(), String> {
    use grapt_types::{
        CompactionDescriptor, CompactionDescriptorParts, CompactionSummary, CompactionTrigger,
        ContextWindowId, NextRequestRef, RetainedHistory, RetentionPolicyVersion,
    };

    let capture = |text: String| -> Result<grapt_types::ArtifactRef, String> {
        let captured = fixture
            .artifacts()?
            .capture(
                Cursor::new(text.into_bytes()),
                CaptureBound::new(65_536, 4096).ok_or("bound")?,
                ArtifactKind::CapturedOutput,
                Sensitivity::Ordinary,
            )
            .map_err(|e| e.to_string())?;
        Ok(captured.reference().clone())
    };
    let summary_text = if selected.removed_bytes > "Use tool.".len() {
        "Use tool."
    } else {
        "x"
    };
    assert!(
        summary_text.len() < selected.removed_bytes,
        "summary must pass the product's progress gate"
    );
    let summary = capture(summary_text.to_owned())?;
    let selection = capture(selected.selection.encode().to_string())?;
    let event = format!("evt_review{}", selected.source_epoch.value());
    let descriptor = CompactionDescriptor::new(CompactionDescriptorParts {
        id: compaction,
        source_session: fixture.session.clone(),
        source_epoch: selected.source_epoch,
        target_window: ContextWindowId::new("review-window").ok_or("window")?,
        target_epoch: selected.source_epoch.next().ok_or("epoch overflow")?,
        trigger: CompactionTrigger::ContextOverflow,
        retention_policy: RetentionPolicyVersion::new(policy).ok_or("policy")?,
        summary: CompactionSummary::ClientReadable { artifact: summary },
        retained: RetainedHistory::DeterministicSelection {
            descriptor: selection.clone(),
        },
        baseline: selection.clone(),
        next_request: NextRequestRef::new(StepNumber::new(2).ok_or("step")?, selection),
    })
    .map_err(|e| format!("{e:?}"))?;
    {
        let aggregate = AggregateId::Session(fixture.session.clone());
        let event = event.parse::<EventId>().map_err(|e| e.to_string())?;
        fixture.on_writer(move |inbox| {
            let held = inbox.store().held_writers();
            let tx = inbox
                .store_mut()
                .governed_transaction()
                .map_err(|e| e.to_string())?;
            grapt_store::compaction::record(
                &tx,
                &event,
                held.token(&aggregate).map_err(|e| e.to_string())?,
                1_788_220_800_010,
                grapt_store::compaction::CompactionAttempt::Settled(&descriptor),
                &mut [],
            )
            .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?.discard();
            Ok::<_, String>(())
        })??;
    }
    Ok(())
}
