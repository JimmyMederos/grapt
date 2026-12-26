//! Snapshot membership follows the real live producer's held-block lifetimes.
use super::*;
use grapt_api::{ProvisionalKind, ProvisionalText};
use grapt_store::event::session_message::{
    ContentAppendedFact, ContentBlockKind, ContentBlockOpenedFact,
};
use grapt_types::{
    ArtifactDigest, ArtifactId, ArtifactRef, CaptureDisposition, ContentOrdinal,
    NormalizedContentItem,
};

#[path = "../../../../test-support/tmp_guard.rs"]
mod tmp_guard;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn begin(sink: &mut LiveSink, block: u32, reasoning: bool) -> TestResult {
    let kind = if reasoning {
        ContentBlockKind::Reasoning
    } else {
        ContentBlockKind::Text
    };
    let fact = ContentBlockOpenedFact::new(
        sink.attempt.clone().ok_or("attempt")?,
        sink.message.clone().ok_or("message")?,
        block,
        kind,
    );
    let position = grapt_session::CommittedPosition {
        event: format!("evt_snapshot_open_{block}").parse()?,
        seq: u64::from(block) + 3,
        created_ms: 10,
    };
    sink.open_block(&position, &fact)?;
    Ok(())
}

fn open(sink: &mut LiveSink, block: u32, reasoning: bool) -> TestResult {
    begin(sink, block, reasoning)?;
    sink.publish_delta(block, &format!("block-{block} Ω"))?;
    Ok(())
}

fn held(sink: &mut LiveSink, block: u32) -> TestResult {
    open(sink, block, true)?;
    sink.offer_fragment(&AttemptFragment::ReasoningClosed {
        block: grapt_provider::BlockOrdinal::new(block),
        state: grapt_provider::AdapterState::none(),
    })?;
    Ok(())
}

fn initialize(
    root: &Path,
    hub: Arc<DogfoodEventHub>,
) -> TestResult<(LiveSink, crate::application::test_gateway::TestGateway)> {
    let (mut sink, gateway) = sink(root, hub)?;
    sink.message = Some("msg_snapshot_blocks".parse()?);
    sink.attempt = Some(PhysicalAttemptId::new("pat_snapshot_blocks").ok_or("attempt")?);
    Ok((sink, gateway))
}

fn has(blocks: &[ProvisionalText], kind: ProvisionalKind, ordinal: u64, text: &str) -> bool {
    blocks.iter().any(|held| {
        held.block.kind == kind
            && held.block.ordinal == ordinal
            && held.text.as_deref() == Some(text)
    })
}

#[test]
fn every_held_reasoning_block_remains_until_its_own_durable_end_or_discard() -> TestResult {
    let root = tmp_guard::Dir::new("grapt-snapshot-held")?;
    let hub = crate::application::event_hub()?;
    let (mut sink, _gateway) = initialize(&root, Arc::clone(&hub))?;
    for block in 0..16 {
        held(&mut sink, block)?;
    }
    open(&mut sink, 16, true)?;
    open(&mut sink, 17, false)?;
    let before = hub.provisional(&sink.session)?;
    assert_eq!(before.len(), 18);
    for ordinal in 0..17 {
        assert!(has(
            &before,
            ProvisionalKind::Reasoning,
            ordinal,
            &format!("block-{ordinal} Ω")
        ));
    }
    assert!(has(&before, ProvisionalKind::Text, 0, "block-17 Ω"));
    capture(&mut sink, 0)?;
    let after = hub.provisional(&sink.session)?;
    assert_eq!(after.len(), 17);
    assert!(!after
        .iter()
        .any(|held| held.block.kind == ProvisionalKind::Reasoning && held.block.ordinal == 0));
    assert!(has(&after, ProvisionalKind::Reasoning, 1, "block-1 Ω"));
    assert!(has(&after, ProvisionalKind::Text, 0, "block-17 Ω"));
    sink.open_blocks_discarded();
    assert!(hub.provisional(&sink.session)?.is_empty());
    Ok(())
}

#[test]
fn refusing_one_open_block_preserves_held_reasoning_and_the_healthy_other_kind() -> TestResult {
    let root = tmp_guard::Dir::new("grapt-snapshot-refusal")?;
    let hub = crate::application::event_hub()?;
    let (mut sink, _gateway) = initialize(&root, Arc::clone(&hub))?;
    held(&mut sink, 0)?;
    held(&mut sink, 1)?;
    open(&mut sink, 2, true)?;
    open(&mut sink, 3, false)?;
    sink.refuse_block(
        2,
        ContentKind::Reasoning,
        ExecutionRefusal::Run("synthetic publication refusal".into()),
    );
    let remaining = hub.provisional(&sink.session)?;
    assert_eq!(remaining.len(), 3);
    assert!(has(&remaining, ProvisionalKind::Reasoning, 0, "block-0 Ω"));
    assert!(has(&remaining, ProvisionalKind::Reasoning, 1, "block-1 Ω"));
    assert!(has(&remaining, ProvisionalKind::Text, 0, "block-3 Ω"));
    assert!(!remaining
        .iter()
        .any(|held| held.block.kind == ProvisionalKind::Reasoning && held.block.ordinal == 2));
    sink.open_blocks_discarded();
    assert!(hub.provisional(&sink.session)?.is_empty());
    Ok(())
}

fn capture(sink: &mut LiveSink, ordinal: u64) -> TestResult {
    let bytes = if ordinal < 16 {
        format!("block-{ordinal} Ω").len() as u64
    } else {
        2 // Deferred "a" and "b" deltas.
    };
    let capture = ContentAppendedFact::new(
        sink.message.clone().ok_or("message")?,
        NormalizedContentItem::new(
            ContentOrdinal::new(ordinal),
            ContentKind::Reasoning,
            ArtifactRef::new(
                ArtifactId::new("art_snapshot_block").ok_or("artifact")?,
                bytes,
                ArtifactDigest::new("sha256:snapshot").ok_or("digest")?,
            ),
        ),
        CaptureDisposition::Complete,
    )?;
    sink.content_captured(
        &grapt_session::CommittedPosition {
            event: format!("evt_snapshot_capture_{ordinal}").parse()?,
            seq: 50 + ordinal,
            created_ms: 20,
        },
        &capture,
    );
    Ok(())
}

#[test]
fn deferred_reasoning_counts_once_per_block_and_reloads_once_or_discards() -> TestResult {
    for discard in [false, true] {
        let root = tmp_guard::Dir::new("grapt-deferred")?;
        let hub = crate::application::event_hub()?;
        let (mut sink, _gateway) = initialize(&root, Arc::clone(&hub))?;
        for block in 0..16 {
            held(&mut sink, block)?;
        }
        open(&mut sink, 16, false)?;
        sink.refuse_block(
            17,
            ContentKind::Reasoning,
            ExecutionRefusal::Run("refused opening".into()),
        );
        let watcher = hub.subscribe_host()?;
        for block in 17..20 {
            if block != 17 {
                begin(&mut sink, block, true)?;
            }
            for text in ["", "a", "b"] {
                sink.offer_fragment(&AttemptFragment::ReasoningDelta {
                    block: grapt_provider::BlockOrdinal::new(block),
                    text: text.into(),
                    state: grapt_provider::AdapterState::none(),
                })?;
            }
            sink.offer_fragment(&AttemptFragment::ReasoningClosed {
                block: grapt_provider::BlockOrdinal::new(block),
                state: grapt_provider::AdapterState::none(),
            })?;
        }
        assert_eq!(sink.deferred_reasoning, 3);
        assert!(sink.refused.is_empty());
        assert_eq!(
            hub.provisional(&sink.session)?.len(),
            grapt_api::wire::MAX_PROVISIONAL_BLOCKS - 1
        );
        assert_eq!(
            drained(&watcher)?
                .iter()
                .filter(|f| f.contains("session.progress"))
                .count(),
            1
        );
        if discard {
            sink.open_blocks_discarded();
            assert!(sink.pending.is_empty() && hub.provisional(&sink.session)?.is_empty());
            assert_eq!(sink.reasoning_ordinal, 0);
            assert!(sink.last_progress_pulse_ms.is_none());
        } else {
            for ordinal in 0..18 {
                capture(&mut sink, ordinal)?;
            }
            assert_eq!(hub.reconcile_counts().unpublished_advisory_notice, 0);
            capture(&mut sink, 18)?;
            assert_eq!(sink.reasoning_ordinal, 19);
            assert_eq!(hub.reconcile_counts().unpublished_advisory_notice, 1);
            assert_eq!(hub.provisional(&sink.session)?.len(), 1);
        }
        assert_eq!(sink.deferred_reasoning, 0);
    }
    Ok(())
}

/// SC-REL-02c: finished reasoning waits for the owner's deferred capture
/// instead of being refused at its close; the capture ends it, and a
/// discarded attempt drops it with a reload for subscribers that saw it.
#[test]
fn held_reasoning_ends_on_its_deferred_capture_or_drops_with_its_attempt() -> TestResult {
    let root = tmp_guard::Dir::new("grapt-held")?;
    for discard in [false, true] {
        let hub = crate::application::event_hub()?;
        let (mut sink, _gateway) = initialize(&root, Arc::clone(&hub))?;
        let subscriber = hub.subscribe_host()?;
        held(&mut sink, 0)?;
        assert!(sink.blocks.is_empty());
        assert_eq!(
            sink.pending.len(),
            1,
            "the closed block waits for its capture"
        );
        if discard {
            sink.open_blocks_discarded();
            assert!(sink.pending.is_empty());
            assert!(
                invalidated(&subscriber),
                "a seen held block makes subscribers reload"
            );
            continue;
        }
        capture(&mut sink, 0)?;
        assert!(sink.pending.is_empty());
        let frames = drained(&subscriber)?;
        assert!(
            frames
                .iter()
                .any(|frame| frame.contains("session.reasoning.ended")),
            "the deferred capture ends the held block"
        );
    }
    Ok(())
}
