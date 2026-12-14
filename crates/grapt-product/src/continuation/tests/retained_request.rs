//! A committed compaction descriptor, and only a committed one, retains its
//! summary before new input, keeping the input's authority.
use super::*;
use crate::continuation::test_support::on_test_writer;
use grapt_engine::continuation::retained::{
    AdmissionDiagnosis, Selection, MAX_SUMMARY_BYTES, RETENTION_POLICY,
};
use grapt_store::artifact::{ArtifactKind, CaptureBound, Sensitivity};
use grapt_types::{
    CompactionDescriptor, CompactionDescriptorParts, CompactionId, CompactionSummary,
    CompactionTrigger, ContextEpoch, ContextWindowId, EventId, NextRequestRef, RetainedHistory,
    RetentionPolicyVersion, StepNumber,
};

fn capture(
    artifacts: &FilesystemArtifactStore,
    text: &str,
) -> Result<grapt_types::ArtifactRef, String> {
    let bound = CaptureBound::new(MAX_SUMMARY_BYTES, 4096).ok_or("capture bound")?;
    let captured = artifacts
        .capture(
            std::io::Cursor::new(text.as_bytes()),
            bound,
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        )
        .map_err(|error| error.to_string())?;
    if !captured.disposition().is_complete() {
        return Err("fixture capture truncated".to_owned());
    }
    Ok(captured.reference().clone())
}

/// Captures the deterministic selection a structural-bound compaction of
/// the continuation's input would retain.
fn capture_selection(
    continuation: &DurableContinuation,
) -> Result<grapt_types::ArtifactRef, String> {
    let selection = Selection {
        session: continuation.session.clone(),
        input: continuation.input.clone(),
        compaction: CompactionId::new("scc-request").ok_or("compaction")?,
        from: 1,
        source_head: 1,
        admission: Some(AdmissionDiagnosis {
            trigger: CompactionTrigger::StructuralBound,
            estimate_basis: "structural-window",
            estimate: 129,
            rebuilt_estimate: None,
            budget: 128,
            removed_bytes: 256,
            retained_bytes: 128,
        }),
        server: None,
        summary_plan: None,
    };
    capture(&continuation.artifacts, &selection.encode().to_string())
}

/// A descriptor whose baseline is the selection itself, or an unrelated
/// artifact when `bad_baseline`.
fn retained_descriptor(
    continuation: &DurableContinuation,
    summary: grapt_types::ArtifactRef,
    selection: grapt_types::ArtifactRef,
    bad_baseline: bool,
) -> Result<CompactionDescriptor, String> {
    CompactionDescriptor::new(CompactionDescriptorParts {
        id: CompactionId::new("scc-request").ok_or("compaction id")?,
        source_session: continuation.session.clone(),
        source_epoch: ContextEpoch::FIRST,
        target_window: ContextWindowId::new("scc-window").ok_or("window")?,
        target_epoch: ContextEpoch::new(1),
        trigger: CompactionTrigger::ContextOverflow,
        retention_policy: RetentionPolicyVersion::new(RETENTION_POLICY).ok_or("policy")?,
        summary: CompactionSummary::ClientReadable { artifact: summary },
        retained: RetainedHistory::DeterministicSelection {
            descriptor: selection.clone(),
        },
        baseline: if bad_baseline {
            capture(&continuation.artifacts, "unrelated baseline")?
        } else {
            selection.clone()
        },
        next_request: NextRequestRef::new(StepNumber::new(1).ok_or("step")?, selection),
    })
    .map_err(|error| format!("descriptor: {error:?}"))
}

/// Records `descriptor` in a governed transaction, committing it only when
/// `publish`; otherwise the transaction rolls back on drop.
fn record_descriptor(
    continuation: &DurableContinuation,
    descriptor: &CompactionDescriptor,
    publish: bool,
) -> Result<(), String> {
    let aggregate = grapt_store::AggregateId::Session(continuation.session.clone());
    let descriptor = descriptor.clone();
    on_test_writer(continuation.test_gateway(), move |inbox| {
        let held = inbox.store().held_writers();
        let tx = inbox
            .store_mut()
            .governed_transaction()
            .map_err(|error| error.to_string())?;
        grapt_store::compaction::record(
            &tx,
            &"evt_scc_request"
                .parse::<EventId>()
                .map_err(|error| error.to_string())?,
            held.token(&aggregate).map_err(|error| error.to_string())?,
            1235,
            grapt_store::compaction::CompactionAttempt::Settled(&descriptor),
            &mut [],
        )
        .map_err(|error| error.to_string())?;
        if publish {
            tx.commit().map_err(|error| error.to_string())?.discard();
        }
        Ok::<_, String>(())
    })?
}

fn assert_summary_precedes_new_input(input: &[CodexInputItem]) {
    assert!(input
        .iter()
        .any(|item| matches!(item, CodexInputItem::Message(message)
            if message.role == MessageRole::Assistant
                && message.content.starts_with(SUMMARY_LABEL)
                && message.content.ends_with("Continue the same task."))));
    assert!(
        matches!(input.last(), Some(CodexInputItem::Message(message))
        if message.role == MessageRole::User && message.content == "hello")
    );
}

#[test]
fn scc_request_uses_only_committed_summary_and_preserves_input_authority() -> Result<(), String> {
    for bad_baseline in [false, true] {
        let (continuation, _scratch) = DurableContinuation::empty_for_test("scc-retained")?;
        let summary = capture(
            &continuation.artifacts,
            "Previous work: read the repository. Continue the same task.",
        )?;
        let selection = capture_selection(&continuation)?;
        // Artifacts alone are not a committed context boundary.
        assert_eq!(continuation.request_input("hello", false)?.len(), 1);
        let descriptor = retained_descriptor(&continuation, summary, selection, bad_baseline)?;
        for publish in [false, true] {
            record_descriptor(&continuation, &descriptor, publish)?;
            if !publish {
                assert_eq!(continuation.request_input("hello", false)?.len(), 1);
            }
        }
        if bad_baseline {
            assert!(continuation
                .request_input("hello", false)
                .is_err_and(|error| error.contains("baseline and request context disagree")));
            continue;
        }
        let (_, identity) = continuation.request_with_identity("hello", false)?;
        assert_eq!(
            identity.as_ref().map(|context| context.window.as_str()),
            Some("scc-window")
        );
        let input = continuation.request_input("hello", false)?;
        assert_summary_precedes_new_input(&input);
        assert!(continuation
            .request_input("changed without admission", false)
            .is_err());
    }
    Ok(())
}
