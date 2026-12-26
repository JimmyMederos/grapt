//! SC-REL-02b: an unfinished block never outlives an attempt the Step retries.
use super::*;
use grapt_provider::{AttemptFailure, AttemptFragment, ProviderFailureClass};
use grapt_types::{AttemptTerminalReason, ProviderFailureClass as TerminalClass};

/// Counts discard notices, so a witness can tell a discard from a block that
/// merely never closed.
#[derive(Debug, Default)]
struct DiscardSink {
    discarded: usize,
}

impl CommittedFactSink for DiscardSink {
    fn offer(&mut self, _fact: &DurableFact) {}
    fn open_blocks_discarded(&mut self) {
        self.discarded += 1;
    }
}

fn provider_failure(class: ProviderFailureClass) -> DurableFact {
    DurableFact::Fragment {
        fragment: Box::new(AttemptFragment::ProviderFailure {
            class,
            classification: None,
            diagnostic: None,
            message: "fixture failure".into(),
            state: state(),
        }),
    }
}

fn attempt_failed(reason: AttemptTerminalReason) -> DurableFact {
    DurableFact::AttemptFailed {
        failure: AttemptFailure::new(reason, "fixture failure"),
    }
}

fn transport_failed() -> AttemptTerminalReason {
    AttemptTerminalReason::ProviderFailure {
        class: TerminalClass::Transport,
    }
}

fn step_failed(reason: StepTerminalReason) -> DurableFact {
    DurableFact::StepFailed {
        failure: crate::owner::StepFailure::new(
            reason,
            grapt_provider::BoundedDetail::from("fixture failure"),
        ),
    }
}

/// Drive `facts` through a fresh owner; return the folded content kinds and
/// payload lengths, the terminal, and how many discards the sink saw.
async fn run(
    label: &str,
    facts: Vec<DurableFact>,
) -> (Vec<(ContentKind, u64)>, StepTerminal, usize) {
    let scratch = Scratch::new(label);
    let store = store();
    let clock = FrozenClock;
    let ids = CountingIds::default();
    let mut owner = match DurableAttemptOwner::elect(
        store.handle(),
        scratch.artifacts(),
        &clock,
        &ids,
        DiscardSink::default(),
        session(),
        step(1),
        None,
    )
    .await
    {
        Ok(owner) => owner,
        Err(error) => panic!("the owner must elect: {error}"),
    };
    drive(&mut owner, facts).await;
    let discarded = owner.sink.discarded;
    let history = history(&store.handle()).await;
    let messages = match history.messages() {
        Ok(messages) => messages,
        Err(error) => panic!("the folded history must render: {error}"),
    };
    assert_eq!(messages.len(), 1, "one Step mints exactly one message");
    let items = match &messages[0].content {
        Some(content) => content
            .items()
            .iter()
            .enumerate()
            .map(|(index, held)| {
                assert_eq!(
                    held.item.ordinal(),
                    ContentOrdinal::new(index as u64),
                    "item ordinals stay gap-free"
                );
                (held.item.kind().clone(), held.item.payload().length())
            })
            .collect(),
        None => Vec::new(),
    };
    let terminal = match &messages[0].terminal {
        Some(terminal) => terminal.clone(),
        None => panic!("the Step wrote its terminal"),
    };
    (items, terminal, discarded)
}

/// The partial reasoning and text of the dropped attempt leave no item; the
/// retry's answer is the message's only content, at the first ordinal.
#[tokio::test]
async fn sc_rel_02b_a_retried_attempt_leaves_no_trace_of_its_unfinished_blocks() {
    let (items, terminal, discarded) = run(
        "retry-discard",
        vec![
            DurableFact::AttemptStarted {
                attempt: attempt("pat_1"),
            },
            reasoning_opened(0),
            reasoning_delta(0, "partial thought"),
            text_opened(1),
            text_delta(1, "half"),
            provider_failure(ProviderFailureClass::Transport),
            attempt_failed(transport_failed()),
            DurableFact::AttemptStarted {
                attempt: attempt("pat_2"),
            },
            text_opened(0),
            text_delta(0, "answer"),
            text_closed(0),
            DurableFact::StepEnded {
                finish: FinishReason::Stop,
            },
        ],
    )
    .await;
    assert_eq!(items, vec![(ContentKind::Text, 6)]);
    assert!(matches!(terminal, StepTerminal::Ended { .. }));
    assert_eq!(discarded, 1);
}

/// Edge (b): the bound refuses the last retry. The final failure stands and
/// the Step terminal resurrects no partial block.
#[tokio::test]
async fn sc_rel_02b_exhausted_retries_fail_the_step_without_resurrecting_a_partial() {
    let (items, terminal, discarded) = run(
        "retry-exhausted",
        vec![
            DurableFact::AttemptStarted {
                attempt: attempt("pat_1"),
            },
            reasoning_opened(0),
            reasoning_delta(0, "partial thought"),
            provider_failure(ProviderFailureClass::RateLimit { retry_after: None }),
            attempt_failed(AttemptTerminalReason::ProviderFailure {
                class: TerminalClass::RateLimit,
            }),
            step_failed(StepTerminalReason::ProviderFailure {
                class: TerminalClass::RateLimit,
            }),
        ],
    )
    .await;
    assert_eq!(items, Vec::new());
    assert!(matches!(terminal, StepTerminal::Failed { .. }));
    assert_eq!(discarded, 1);
}

/// A no-progress stall before visible output retries like a transport drop.
#[tokio::test]
async fn sc_rel_02b_a_stall_mid_reasoning_discards_the_partial_before_its_retry() {
    let (items, _, discarded) = run(
        "retry-stall",
        vec![
            DurableFact::AttemptStarted {
                attempt: attempt("pat_1"),
            },
            reasoning_opened(0),
            reasoning_delta(0, "partial thought"),
            attempt_failed(AttemptTerminalReason::ProviderFailure {
                class: TerminalClass::NoProgressTimeout,
            }),
            DurableFact::AttemptStarted {
                attempt: attempt("pat_2"),
            },
            text_opened(0),
            text_delta(0, "answer"),
            text_closed(0),
            DurableFact::StepEnded {
                finish: FinishReason::Stop,
            },
        ],
    )
    .await;
    assert_eq!(items, vec![(ContentKind::Text, 6)]);
    assert_eq!(discarded, 1);
}

/// Edge (a): an interrupt and a failure that ends the Step keep today's
/// behaviour — the Step terminal closes the partial into the failed Step.
#[tokio::test]
async fn sc_rel_02b_an_interrupt_or_terminal_failure_keeps_the_partial() {
    let interrupted = AttemptTerminalReason::Interrupted {
        by: InterruptionSource::User,
    };
    let refused = AttemptTerminalReason::ProviderFailure {
        class: TerminalClass::Authentication,
    };
    for (label, failure, fragment) in [
        ("keep-interrupt", interrupted.clone(), None),
        (
            "keep-terminal",
            refused,
            Some(provider_failure(ProviderFailureClass::Authentication)),
        ),
        // The retryable failure arrived, then an interrupt settled the
        // attempt before the Step could retry it: the interrupt decides.
        (
            "keep-interrupt-after-retryable",
            interrupted,
            Some(provider_failure(ProviderFailureClass::Transport)),
        ),
    ] {
        let mut facts = vec![
            DurableFact::AttemptStarted {
                attempt: attempt("pat_1"),
            },
            text_opened(0),
            text_delta(0, "partial"),
        ];
        facts.extend(fragment);
        facts.push(attempt_failed(failure));
        facts.push(step_failed(StepTerminalReason::Interrupted {
            by: InterruptionSource::User,
        }));
        let (items, terminal, discarded) = run(label, facts).await;
        assert_eq!(items, vec![(ContentKind::Text, 7)], "{label}");
        assert!(matches!(terminal, StepTerminal::Failed { .. }), "{label}");
        assert_eq!(discarded, 0, "{label}");
    }
}

/// Edge (c): a block that closed before the failure is visible output, so
/// the Step stops; that block is committed exactly once and the partial after
/// it is kept as the failed Step's truth.
#[tokio::test]
async fn sc_rel_02b_a_closed_block_before_the_failure_commits_exactly_once() {
    let (items, terminal, discarded) = run(
        "retry-closed",
        vec![
            DurableFact::AttemptStarted {
                attempt: attempt("pat_1"),
            },
            text_opened(0),
            text_delta(0, "shown"),
            text_closed(0),
            reasoning_opened(1),
            reasoning_delta(1, "partial"),
            provider_failure(ProviderFailureClass::Transport),
            attempt_failed(transport_failed()),
            step_failed(StepTerminalReason::ProviderFailure {
                class: TerminalClass::Transport,
            }),
        ],
    )
    .await;
    assert_eq!(
        items,
        vec![(ContentKind::Text, 5), (ContentKind::Reasoning, 7)]
    );
    assert!(matches!(terminal, StepTerminal::Failed { .. }));
    assert_eq!(discarded, 0);
}

/// Process loss after a discard: the owner is dropped with no Step terminal,
/// as a crash would leave it. Folding the log twice yields the retry's item
/// alone, at the first ordinal, and no terminal for the restart to resurrect.
#[tokio::test]
async fn sc_rel_02b_a_crash_after_a_discard_folds_only_committed_items() {
    let scratch = Scratch::new("retry-crash");
    let store = store();
    let clock = FrozenClock;
    let ids = CountingIds::default();
    {
        let mut owner = match DurableAttemptOwner::elect(
            store.handle(),
            scratch.artifacts(),
            &clock,
            &ids,
            DiscardSink::default(),
            session(),
            step(1),
            None,
        )
        .await
        {
            Ok(owner) => owner,
            Err(error) => panic!("the owner must elect: {error}"),
        };
        drive(
            &mut owner,
            vec![
                DurableFact::AttemptStarted {
                    attempt: attempt("pat_1"),
                },
                text_opened(0),
                text_delta(0, "half"),
                provider_failure(ProviderFailureClass::Transport),
                attempt_failed(transport_failed()),
                DurableFact::AttemptStarted {
                    attempt: attempt("pat_2"),
                },
                text_opened(0),
                text_delta(0, "answer"),
                text_closed(0),
            ],
        )
        .await;
    }
    let fold = |history: MessageHistory| {
        let messages = match history.messages() {
            Ok(messages) => messages,
            Err(error) => panic!("the folded history must render: {error}"),
        };
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].terminal, None, "the lost Step has no terminal");
        match &messages[0].content {
            Some(content) => content
                .items()
                .iter()
                .map(|held| {
                    (
                        held.item.ordinal(),
                        held.item.kind().clone(),
                        held.item.payload().length(),
                    )
                })
                .collect::<Vec<_>>(),
            None => Vec::new(),
        }
    };
    let first = fold(history(&store.handle()).await);
    assert_eq!(first, vec![(ContentOrdinal::FIRST, ContentKind::Text, 6)]);
    assert_eq!(
        fold(history(&store.handle()).await),
        first,
        "replay is deterministic"
    );
}

/// SC-REL-02c: finished reasoning with nothing visible after it is held, so
/// a drop discards it with the unfinished text; the retry re-thinks.
#[tokio::test]
async fn sc_rel_02c_a_drop_after_finished_reasoning_discards_it_and_rethinks() {
    let (items, terminal, discarded) = run(
        "retry-finished-reasoning",
        vec![
            DurableFact::AttemptStarted {
                attempt: attempt("pat_1"),
            },
            reasoning_opened(0),
            reasoning_delta(0, "first thought"),
            reasoning_closed(0),
            text_opened(1),
            text_delta(1, "half"),
            provider_failure(ProviderFailureClass::Transport),
            attempt_failed(transport_failed()),
            DurableFact::AttemptStarted {
                attempt: attempt("pat_2"),
            },
            reasoning_opened(0),
            reasoning_delta(0, "rethought"),
            reasoning_closed(0),
            text_opened(1),
            text_delta(1, "answer"),
            text_closed(1),
            DurableFact::StepEnded {
                finish: FinishReason::Stop,
            },
        ],
    )
    .await;
    assert_eq!(
        items,
        vec![(ContentKind::Reasoning, 9), (ContentKind::Text, 6)],
        "only the retry's reasoning, ahead of its answer"
    );
    assert!(matches!(terminal, StepTerminal::Ended { .. }));
    assert_eq!(discarded, 1);
}

/// Held reasoning is the failed Step's truth when nothing retries: an
/// interrupt commits it once, at the Step terminal.
#[tokio::test]
async fn sc_rel_02c_an_interrupt_after_finished_reasoning_commits_it_once() {
    let (items, terminal, discarded) = run(
        "keep-finished-reasoning",
        vec![
            DurableFact::AttemptStarted {
                attempt: attempt("pat_1"),
            },
            reasoning_opened(0),
            reasoning_delta(0, "first thought"),
            reasoning_closed(0),
            attempt_failed(AttemptTerminalReason::Interrupted {
                by: InterruptionSource::User,
            }),
            step_failed(StepTerminalReason::Interrupted {
                by: InterruptionSource::User,
            }),
        ],
    )
    .await;
    assert_eq!(items, vec![(ContentKind::Reasoning, 13)]);
    assert!(matches!(terminal, StepTerminal::Failed { .. }));
    assert_eq!(discarded, 0);
}

async fn first_attempt<'a>(
    scratch: &Scratch,
    store: &InboxGatewayOwner,
    ids: &'a CountingIds,
) -> Result<DurableAttemptOwner<'a, FilesystemArtifactStore, DiscardSink>, Box<dyn std::error::Error>>
{
    let mut owner = DurableAttemptOwner::elect(
        store.handle(),
        scratch.artifacts(),
        &FrozenClock,
        ids,
        DiscardSink::default(),
        session(),
        step(1),
        None,
    )
    .await?
    .with_reasoning_spill(ReasoningSpillPolicy::PrivateDirectory(scratch.0.clone()));
    owner.commit(started("pat_1")).await?;
    Ok(owner)
}

/// Both a long run of tiny summaries and a single large replay can exhaust
/// the in-memory hold. Neither may change the request a retry will send.
#[tokio::test]
async fn long_reasoning_drop_discards_every_block_and_retries_cleanly(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = Scratch::new("retry-spill");
    let store = store();
    let ids = CountingIds::default();
    let mut owner = first_attempt(&scratch, &store, &ids).await?;
    for block in 0..100 {
        owner.commit(reasoning_opened(block)).await?;
        owner.commit(reasoning_closed(block)).await?;
    }
    assert!(owner.held.prefix.is_empty());
    for block in 100..205 {
        owner.commit(reasoning_opened(block)).await?;
        owner.commit(reasoning_delta(block, "r")).await?;
        owner.commit(reasoning_closed(block)).await?;
        assert!(!owner.committed_output(), "summary {block}");
        assert_eq!(
            owner.held.prefix.len(),
            ((block - 99) as usize).min(MAX_HELD_REASONING_BLOCKS)
        );
        assert_eq!(owner.held.bytes, owner.held.prefix.len() as u64);
    }
    drive(
        &mut owner,
        vec![
            reasoning_opened(205),
            signed_close(205, "s".repeat(AdapterState::MAX_BYTES))?,
            reasoning_opened(206),
            reasoning_delta(206, "unfinished"),
            provider_failure(ProviderFailureClass::Transport),
            attempt_failed(transport_failed()),
        ],
    )
    .await;
    assert!(!owner.committed_output());
    assert_eq!(owner.sink.discarded, 1);
    assert!(owner.held.prefix.is_empty());
    assert_eq!(owner.held.bytes, 0);
    assert_eq!(owner.state.next_ordinal(), ContentOrdinal::FIRST);
    drive(
        &mut owner,
        vec![
            started("pat_2"),
            reasoning_opened(0),
            reasoning_delta(0, "fresh"),
            reasoning_closed(0),
            text_opened(1),
            text_delta(1, "answer"),
            text_closed(1),
        ],
    )
    .await;
    assert!(owner.committed_output());
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::Stop,
        })
        .await?;
    let messages = history(&store.handle()).await.messages()?;
    assert_eq!(messages.len(), 1);
    assert!(matches!(
        messages[0].terminal,
        Some(StepTerminal::Ended { .. })
    ));
    let items = messages[0].content.as_ref().ok_or("missing retry")?.items();
    assert_eq!(items.len(), 2);
    for (index, expected) in ["fresh", "answer"].iter().enumerate() {
        assert_eq!(
            items[index].item.ordinal(),
            ContentOrdinal::new(index as u64)
        );
        let budget = grapt_store::artifact::ReadBudget::new(64).ok_or("budget")?;
        assert_eq!(
            owner
                .artifacts
                .fetch(items[index].item.payload(), 0, budget)?
                .bytes(),
            expected.as_bytes()
        );
    }
    Ok(())
}

fn signed_close(
    block: u32,
    replay: String,
) -> Result<DurableFact, grapt_provider::AdapterStateTooLarge> {
    Ok(DurableFact::Fragment {
        fragment: Box::new(AttemptFragment::ReasoningClosed {
            block: BlockOrdinal::new(block),
            state: AdapterState::retain(replay)?,
        }),
    })
}

#[tokio::test]
async fn spilled_reasoning_and_replay_survive_until_text_or_tool_output(
) -> Result<(), Box<dyn std::error::Error>> {
    for tool in [false, true] {
        let scratch = Scratch::new("reasoning-order");
        let store = store();
        let ids = CountingIds::default();
        let mut owner = first_attempt(&scratch, &store, &ids).await?;
        let mut expected = Vec::new();
        for block in 0..45 {
            let text = format!("summary {block} Ω");
            let replay = match block {
                0 => "x".repeat(MAX_HELD_REASONING_BYTES as usize - text.len()),
                1 => "y".repeat(AdapterState::MAX_BYTES),
                2 => String::new(),
                _ => format!("opaque {block}"),
            };
            owner.commit(reasoning_opened(block)).await?;
            if block != 3 {
                owner.commit(reasoning_delta(block, &text)).await?;
                expected.push((ContentKind::Reasoning, text));
            }
            owner.commit(signed_close(block, replay.clone())?).await?;
            expected.push((ContentKind::Opaque, replay));
            assert!(!owner.committed_output());
            assert_eq!(owner.held.bytes, MAX_HELD_REASONING_BYTES);
            assert_eq!(owner.held.prefix.len(), 1);
        }
        if tool {
            let call = ToolCallId::new("call_read").ok_or("call")?;
            expected.push((ContentKind::Tool { call: call.clone() }, "{}".into()));
            owner
                .commit(DurableFact::Fragment {
                    fragment: Box::new(AttemptFragment::ToolCalled {
                        call,
                        tool: "read".into(),
                        input: "{}".into(),
                        execution: grapt_types::ToolExecution::Local,
                        state: state(),
                    }),
                })
                .await?;
        } else {
            expected.push((ContentKind::Text, "answer".into()));
            drive(
                &mut owner,
                vec![text_opened(45), text_delta(45, "answer"), text_closed(45)],
            )
            .await;
        }
        assert!(owner.committed_output());
        assert!(owner.held.prefix.is_empty());
        assert_eq!(owner.held.bytes, 0);
        if tool {
            drive(
                &mut owner,
                vec![
                    provider_failure(ProviderFailureClass::Transport),
                    attempt_failed(transport_failed()),
                    step_failed(StepTerminalReason::ProviderFailure {
                        class: TerminalClass::Transport,
                    }),
                ],
            )
            .await;
            assert_eq!(owner.sink.discarded, 0);
        } else {
            owner
                .commit(DurableFact::StepEnded {
                    finish: FinishReason::Stop,
                })
                .await?;
        }
        let messages = history(&store.handle()).await.messages()?;
        let items = messages[0]
            .content
            .as_ref()
            .ok_or("missing output")?
            .items();
        assert_eq!(items.len(), expected.len());
        for (index, (held, (kind, bytes))) in items.iter().zip(expected).enumerate() {
            assert_eq!(held.item.ordinal(), ContentOrdinal::new(index as u64));
            assert_eq!(held.item.kind(), &kind);
            assert_eq!(held.disposition, CaptureDisposition::Complete);
            let budget =
                grapt_store::artifact::ReadBudget::new(MAX_BLOCK_CAPTURE_BYTES).ok_or("budget")?;
            assert_eq!(
                owner
                    .artifacts
                    .fetch(held.item.payload(), 0, budget)?
                    .bytes(),
                bytes.as_bytes()
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn unavailable_or_full_spill_commits_through_the_current_block_and_continues(
) -> Result<(), Box<dyn std::error::Error>> {
    // 32 one-MiB records fit only if framing is mistakenly left uncharged.
    for (mode, blocks, size) in [
        ("memory", 17, 1),
        ("memory", 2, AdapterState::MAX_BYTES),
        ("missing", 17, 1),
        ("short-write", 18, 1),
        ("tiny", 16 + 1_024 + 1, 1),
        ("full", 33, AdapterState::MAX_BYTES),
    ] {
        let scratch = Scratch::new(mode);
        let store = store();
        let ids = CountingIds::default();
        let mut owner = if mode == "memory" {
            let memory = FilesystemArtifactStore::in_memory(b"key".to_vec(), Box::new(FrozenClock));
            let mut owner = DurableAttemptOwner::elect(
                store.handle(),
                memory,
                &FrozenClock,
                &ids,
                DiscardSink::default(),
                session(),
                step(1),
                None,
            )
            .await?;
            owner.commit(started("pat_1")).await?;
            owner
        } else {
            let owner = first_attempt(&scratch, &store, &ids).await?;
            if mode == "missing" {
                owner.with_reasoning_spill(ReasoningSpillPolicy::PrivateDirectory(
                    scratch.0.join("absent"),
                ))
            } else {
                owner
            }
        };
        for block in 0..blocks {
            if mode == "short-write" && block + 1 == blocks {
                owner.held.simulate_short_write(&scratch.0)?;
            }
            owner.commit(reasoning_opened(block)).await?;
            owner.commit(signed_close(block, "x".repeat(size))?).await?;
            assert_eq!(
                owner.committed_output(),
                block + 1 == blocks,
                "{mode} {block}"
            );
        }
        assert!(owner.held.is_empty());
        if mode == "memory" {
            assert!(!scratch.0.exists());
        }
        drive(
            &mut owner,
            vec![
                text_opened(blocks),
                text_delta(blocks, "ok"),
                text_closed(blocks),
                DurableFact::StepEnded {
                    finish: FinishReason::Stop,
                },
            ],
        )
        .await;
        let messages = history(&store.handle()).await.messages()?;
        let items = messages[0].content.as_ref().ok_or("output")?.items();
        assert_eq!(items.len(), blocks as usize + 1);
        for held in &items[..blocks as usize] {
            assert_eq!(held.item.kind(), &ContentKind::Opaque);
            assert_eq!(held.item.payload().length(), size as u64);
        }
        assert_eq!(items[blocks as usize].item.kind(), &ContentKind::Text);
    }
    Ok(())
}
