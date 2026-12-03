use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Default)]
struct Fixed(AtomicU64);
impl ClockAuthority for Fixed {
    fn now(&self) -> grapt_types::Timestamp {
        grapt_types::Timestamp::from_millis(1234)
    }
}
impl IdAuthority for Fixed {
    fn mint(&self) -> grapt_types::IdToken {
        grapt_types::IdToken::new(format!(
            "summarytest{}",
            self.0.fetch_add(1, Ordering::Relaxed)
        ))
        .unwrap_or_else(|| panic!("non-empty identity"))
    }
}

#[tokio::test]
#[expect(clippy::too_many_lines, reason = "legacy")]
async fn rejected_summary_retains_bounded_content_and_reported_terminal_usage() -> Result<(), String>
{
    use grapt_provider::{AdapterState, BlockOrdinal, FinishReason};
    use grapt_types::{TokenCount, UsageField};
    let (continuation, _scratch) = DurableContinuation::empty_for_test("summary-rejection")?;
    let fixed = Arc::new(Fixed::default());
    let mut owner = SummaryOwner {
        gateway: continuation.test_gateway().clone(),
        artifacts: continuation.artifacts.clone(),
        session: continuation.session.clone(),
        ids: fixed.clone(),
        clock: fixed,
        compaction: CompactionId::new("summary-rejection").ok_or("compaction")?,
        step: StepNumber::new(1).ok_or("step")?,
        text: String::new(),
        coordinates: None,
        compaction_states: Vec::new(),
        tokens: None,
        other_items: 0,
        rejection: None,
        rejected_fragments: 0,
        write_unknown: false,
    };
    owner
        .commit(DurableFact::AttemptStarted {
            attempt: grapt_types::PhysicalAttemptId::new("summary-attempt").ok_or("attempt")?,
        })
        .await
        .map_err(|e| e.reason)?;
    for _ in 0..=super::compaction::MAX_COMPACTION_ITEMS {
        owner
            .commit(DurableFact::Fragment {
                fragment: Box::new(AttemptFragment::ReasoningClosed {
                    block: BlockOrdinal::new(0),
                    state: AdapterState::retain("{\"kind\":\"openai-compaction-v1\"}")
                        .map_err(|e| format!("{e:?}"))?,
                }),
            })
            .await
            .map_err(|e| e.reason)?;
    }
    assert_eq!(owner.rejection, Some(Rejection::TooManyItems));
    assert_eq!(
        owner.compaction_states.len(),
        super::compaction::MAX_COMPACTION_ITEMS
    );
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::TextDelta {
                block: BlockOrdinal::new(0),
                text: "ignored".repeat(12_000),
                state: AdapterState::none(),
            }),
        })
        .await
        .map_err(|e| e.reason)?;
    assert!(owner.text.is_empty());
    let field = |count| {
        TokenCount::new(count)
            .map(UsageField::reported)
            .map_err(|e| e.to_string())
    };
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ProviderTerminal {
                finish: FinishReason::Stop,
                state: AdapterState::none(),
                usage: Some(TokenUsage::new(
                    field(10_000)?,
                    field(500)?,
                    field(100)?,
                    field(0)?,
                    field(9_500)?,
                    field(0)?,
                    field(10_100)?,
                )),
            }),
        })
        .await
        .map_err(|e| e.reason)?;
    owner
        .commit(DurableFact::AttemptEnded {
            finish: FinishReason::Stop,
        })
        .await
        .map_err(|e| e.reason)?;
    let (raw, ended): (String, String) =
        super::test_support::on_test_writer(continuation.test_gateway(), |inbox| {
            let raw = inbox
                .store()
                .connection()
                .query_row(
                    "SELECT data FROM event WHERE type='session.compaction.call.usage.1'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            let ended = inbox
                .store()
                .connection()
                .query_row(
                    "SELECT data FROM event WHERE type='session.compaction.call.ended.1'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            Ok::<_, String>((raw, ended))
        })??;
    let fact = grapt_event::session_message::decode_observed(
        &serde_json::from_str(&raw).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(fact.usage().phase(), UsageObservationPhase::Terminal);
    assert_eq!(fact.usage().cache_read_input_tokens().value(), Some(9_500));
    let (_, outcome) =
        compaction_call::decode_ended(&serde_json::from_str(&ended).map_err(|e| e.to_string())?)?;
    assert_eq!(outcome, CallEnd::Failed);
    Ok(())
}

/// Runs the first commit, then panics: the append is durable, and its answer
/// cannot say so.
#[derive(Debug)]
struct PanicAfterCommit(std::sync::atomic::AtomicBool);

impl grapt_store::commit_executor::CommitExecutor for PanicAfterCommit {
    fn execute(&self, work: &mut dyn FnMut()) {
        work();
        if self.0.swap(false, Ordering::SeqCst) {
            panic!("injected panic after COMMIT");
        }
    }
}

#[tokio::test]
async fn an_append_with_an_unknown_outcome_leaves_the_summary_owner_spent() -> Result<(), String> {
    let (continuation, _scratch) = DurableContinuation::empty_for_test("summary-unknown")?;
    let fixed = Arc::new(Fixed::default());
    let inbox = continuation.test_gateway().clone();
    let mut owner = SummaryOwner {
        gateway: inbox.clone(),
        artifacts: continuation.artifacts.clone(),
        session: continuation.session,
        ids: fixed.clone(),
        clock: fixed,
        compaction: CompactionId::new("summary-unknown").ok_or("compaction")?,
        step: StepNumber::new(1).ok_or("step")?,
        text: String::new(),
        coordinates: None,
        compaction_states: Vec::new(),
        tokens: None,
        other_items: 0,
        rejection: None,
        rejected_fragments: 0,
        write_unknown: false,
    };
    let fault = Arc::new(PanicAfterCommit(std::sync::atomic::AtomicBool::new(true)));
    super::test_support::on_test_writer(&inbox, move |inbox| {
        inbox.store_mut().install_commit_executor(fault);
    })?;
    let started = || DurableFact::AttemptStarted {
        attempt: grapt_types::PhysicalAttemptId::new("summary-unknown-attempt")
            .unwrap_or_else(|| panic!("attempt identity")),
    };
    assert!(owner.commit(started()).await.is_err());
    assert!(
        owner.commit(started()).await.is_err(),
        "an owner with an unknown append must refuse"
    );
    let count: i64 = super::test_support::on_test_writer(&inbox, |inbox| {
        inbox
            .store()
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM event WHERE type LIKE 'session.compaction.call.started.%'",
                [],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    })??;
    assert_eq!(count, 1);
    Ok(())
}
