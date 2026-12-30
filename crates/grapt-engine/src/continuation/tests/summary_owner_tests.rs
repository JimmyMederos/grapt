use super::*;
use crate::continuation::summary_owner::*;
use grapt_provider::{AttemptFragment, TokenUsage};
use grapt_runtime::{AttemptOwner, DurableFact};
use grapt_store::event::compaction_call::{self, CallEnd};
use grapt_types::{ClockAuthority, CompactionId, IdAuthority, StepNumber, UsageObservationPhase};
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

/// A fresh summary owner for compaction `name` at step one, minting
/// identities and time from `fixed`.
fn summary_owner(
    continuation: &DurableContinuation,
    name: &str,
    fixed: Arc<Fixed>,
) -> Result<SummaryOwner, String> {
    Ok(SummaryOwner::new(
        continuation.test_gateway().clone(),
        continuation.artifacts.clone(),
        continuation.session.clone(),
        fixed.clone(),
        fixed,
        CompactionId::new(name).ok_or("compaction")?,
        StepNumber::new(1).ok_or("step")?,
    ))
}

/// Terminal usage a provider reports, with 9,500 cache-read input tokens.
fn reported_terminal_usage() -> Result<TokenUsage, String> {
    use grapt_types::{TokenCount, UsageField};
    let field = |count| {
        TokenCount::new(count)
            .map(UsageField::reported)
            .map_err(|e| e.to_string())
    };
    Ok(TokenUsage::new(
        field(10_000)?,
        field(500)?,
        field(100)?,
        field(0)?,
        field(9_500)?,
        field(0)?,
        field(10_100)?,
    ))
}

/// Commits one more compaction state than the owner may retain.
async fn commit_too_many_compaction_states(owner: &mut SummaryOwner) -> Result<(), String> {
    use grapt_provider::{AdapterState, BlockOrdinal};
    for _ in 0..=crate::continuation::retained::MAX_COMPACTION_ITEMS {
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
    Ok(())
}

/// The data of the single stored event of type `event_type`.
fn stored_event_data(
    continuation: &DurableContinuation,
    event_type: &str,
) -> Result<String, String> {
    let event_type = event_type.to_owned();
    super::on_test_writer(continuation.test_gateway(), move |inbox| {
        inbox
            .store()
            .connection()
            .query_row(
                "SELECT data FROM event WHERE type=?1",
                [event_type],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())
    })?
}

#[tokio::test]
async fn only_the_rejected_stream_drain_cutoff_marks_owner_errors_recoverable(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_provider::{AdapterState, BlockOrdinal, FinishReason};
    let (continuation, _scratch) = DurableContinuation::empty_for_test("drain-bound")?;
    let mut owner = summary_owner(&continuation, "drain-bound", Arc::new(Fixed::default()))?;
    let delta = |text| DurableFact::Fragment {
        fragment: Box::new(AttemptFragment::TextDelta {
            block: BlockOrdinal::new(0),
            text,
            state: AdapterState::none(),
        }),
    };
    owner
        .commit(delta("x".repeat(
            crate::continuation::retained::MAX_SUMMARY_BYTES as usize + 1,
        )))
        .await
        .map_err(|e| e.reason)?;
    assert_eq!(owner.rejection(), Some(Rejection::TextBound));
    for _ in 0..64 {
        owner
            .commit(delta("ignored".into()))
            .await
            .map_err(|e| e.reason)?;
        assert!(!owner.drain_bound_exceeded());
    }
    assert!(owner.commit(delta("ignored".into())).await.is_err());
    assert!(owner.drain_bound_exceeded());
    // A terminal without an attempt is an integrity failure even after rejection.
    assert!(owner
        .commit(DurableFact::AttemptEnded {
            finish: FinishReason::Stop
        })
        .await
        .is_err());
    assert!(!owner.drain_bound_exceeded());
    Ok(())
}

#[tokio::test]
async fn rejected_summary_retains_bounded_content_and_reported_terminal_usage() -> Result<(), String>
{
    use grapt_provider::{AdapterState, BlockOrdinal, FinishReason};
    let (continuation, _scratch) = DurableContinuation::empty_for_test("summary-rejection")?;
    let mut owner = summary_owner(
        &continuation,
        "summary-rejection",
        Arc::new(Fixed::default()),
    )?;
    owner
        .commit(DurableFact::AttemptStarted {
            attempt: grapt_types::PhysicalAttemptId::new("summary-attempt").ok_or("attempt")?,
        })
        .await
        .map_err(|e| e.reason)?;
    commit_too_many_compaction_states(&mut owner).await?;
    assert_eq!(owner.rejection(), Some(Rejection::TooManyItems));
    let over = crate::continuation::retained::MAX_COMPACTION_ITEMS + 1;
    assert_eq!(owner.compaction_items(), over);
    assert_eq!(
        owner.compaction_states().len(),
        crate::continuation::retained::MAX_COMPACTION_ITEMS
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
    assert!(owner.text().is_empty());
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ProviderTerminal {
                finish: FinishReason::Stop,
                state: AdapterState::none(),
                usage: Some(reported_terminal_usage()?),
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
    let raw = stored_event_data(&continuation, "session.compaction.call.usage.1")?;
    let ended = stored_event_data(&continuation, "session.compaction.call.ended.1")?;
    let fact = grapt_store::event::session_message::decode_observed(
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
    let mut owner = summary_owner(&continuation, "summary-unknown", fixed)?;
    let fault = Arc::new(PanicAfterCommit(std::sync::atomic::AtomicBool::new(true)));
    super::on_test_writer(&inbox, move |inbox| {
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
    let count: i64 = super::on_test_writer(&inbox, |inbox| {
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

#[tokio::test]
async fn keep_alives_and_output_show_that_a_summary_is_alive() -> Result<(), String> {
    use grapt_provider::{AdapterState, BlockOrdinal};
    let (continuation, _scratch) = DurableContinuation::empty_for_test("summary-alive")?;
    let signs = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&signs);
    let mut owner = summary_owner(&continuation, "summary-alive", Arc::default())?.with_liveness(
        Box::new(move || {
            seen.fetch_add(1, Ordering::Relaxed);
        }),
    );
    owner.observe(grapt_runtime::Observation::ProviderHeartbeat);
    for text in ["", "a word"] {
        let fragment = Box::new(AttemptFragment::TextDelta {
            block: BlockOrdinal::new(0),
            text: text.to_owned(),
            state: AdapterState::none(),
        });
        owner
            .commit(DurableFact::Fragment { fragment })
            .await
            .map_err(|error| error.reason)?;
    }
    assert_eq!(
        signs.load(Ordering::Relaxed),
        2,
        "an empty delta is no sign"
    );
    Ok(())
}
