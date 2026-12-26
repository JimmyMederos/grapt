use super::*;
use crate::commit_fault;
use std::sync::atomic::AtomicUsize;

#[derive(Debug, Default)]
struct Commits(AtomicUsize);
impl grapt_store::commit_executor::CommitExecutor for Commits {
    fn execute(&self, work: &mut dyn FnMut()) {
        self.0.fetch_add(1, Ordering::SeqCst);
        work();
    }
}

/// Counts every commit on `store` and, when `refuse`, vetoes the first event
/// insert. The veto lasts while the returned fault is held.
async fn counted_commits(
    store: &InboxGateway,
    refuse: bool,
) -> Result<(Option<commit_fault::CommitFault>, Arc<Commits>), Box<dyn std::error::Error>> {
    Ok(store
        .exclusive(move |inbox| {
            let fault = match refuse {
                true => Some(commit_fault::CommitFault::install(
                    inbox.store_mut(),
                    rusqlite::hooks::Action::SQLITE_INSERT,
                    "event",
                    0,
                )?),
                false => None,
            };
            let commits = Arc::new(Commits::default());
            inbox.store_mut().install_commit_executor(commits.clone());
            Ok::<_, rusqlite::Error>((fault, commits))
        })
        .await??)
}

/// An owner whose sink reads committed coordinates back from `store`, with
/// its first attempt open.
async fn opened<'a>(
    scratch: &Scratch,
    store: &InboxGateway,
    clock: &'a FrozenClock,
    ids: &'a CountingIds,
    name: &str,
) -> Result<
    DurableAttemptOwner<'a, FilesystemArtifactStore, CoordinateSink>,
    Box<dyn std::error::Error>,
> {
    let sink = CoordinateSink {
        store: store.clone(),
        notices: Vec::new(),
    };
    let mut owner = DurableAttemptOwner::elect(
        store.clone(),
        scratch.artifacts(),
        clock,
        ids,
        sink,
        session(),
        step(1),
        None,
    )
    .await?;
    owner
        .commit(DurableFact::AttemptStarted {
            attempt: attempt(name),
        })
        .await?;
    Ok(owner)
}

#[tokio::test]
async fn native_tool_replay_and_input_commit_atomically_with_identity(
) -> Result<(), Box<dyn std::error::Error>> {
    for refuse in [false, true] {
        assert_tool_replay_commit(refuse).await?;
    }
    Ok(())
}

async fn assert_tool_replay_commit(refuse: bool) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = Scratch::new("native-tool-replay");
    let store = store();
    let clock = FrozenClock;
    let ids = CountingIds::default();
    let mut owner = opened(
        &scratch,
        &store.handle(),
        &clock,
        &ids,
        "native-tool-replay",
    )
    .await?;
    let (_fault, commits) = counted_commits(&store.handle(), refuse).await?;
    let replay = r#"{"functionCall":{"id":"signed-call","name":"read","args":{}},"thoughtSignature":"synthetic-signature"}"#;
    let input = r#"{"path":"example.txt"}"#;
    let result = owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call: ToolCallId::new("signed-call").ok_or("call")?,
                tool: "read".into(),
                input: input.into(),
                execution: grapt_types::ToolExecution::Local,
                state: AdapterState::retain(replay)?,
            }),
        })
        .await;
    assert_eq!(result.is_err(), refuse);
    let persisted = rows(&store.handle()).await;
    let identities: Vec<_> = persisted
        .iter()
        .filter(|(_, kind, _)| kind.starts_with("session.tool.input.started."))
        .collect();
    let contents: Vec<_> = persisted
        .iter()
        .filter(|(_, kind, _)| kind == "session.content.appended.1")
        .collect();
    if refuse {
        assert!(
            identities.is_empty(),
            "replay refusal must roll identity back"
        );
        assert!(
            contents.is_empty(),
            "replay refusal must roll tool input back"
        );
        assert!(owner.sink.notices.is_empty());
        assert_eq!(owner.state.next_ordinal(), ContentOrdinal::FIRST);
        assert_eq!(
            commits.0.load(Ordering::SeqCst),
            1,
            "the injected commit veto was attempted"
        );
    } else {
        assert_eq!(identities.len(), 1);
        assert_eq!(contents.len(), 2);
        assert_eq!(commits.0.load(Ordering::SeqCst), 1);
        assert_eq!(owner.sink.notices.len(), 2);
        assert_eq!(owner.state.next_ordinal(), ContentOrdinal::new(2));
        for (row, expected, sensitivity) in [
            (contents[0], input, Sensitivity::Ordinary),
            (contents[1], replay, Sensitivity::SecretBearing),
        ] {
            let fact = grapt_store::event::session_message::decode_appended(&row.2)?;
            let reference = fact.item().payload();
            assert_eq!(
                owner.artifacts.stat(reference.id())?.sensitivity(),
                sensitivity
            );
            let budget = grapt_store::artifact::ReadBudget::new(4096).ok_or("read budget")?;
            assert_eq!(
                owner.artifacts.fetch(reference, 0, budget)?.bytes(),
                expected.as_bytes()
            );
        }
        assert_eq!(contents[1].2["item"]["kind"], "opaque");
    }
    Ok(())
}

#[tokio::test]
async fn tool_identity_and_input_commit_together_or_neither_is_published(
) -> Result<(), Box<dyn std::error::Error>> {
    for execution in [
        grapt_types::ToolExecution::Local,
        grapt_types::ToolExecution::ProviderHosted,
    ] {
        let scratch = Scratch::new(match execution {
            grapt_types::ToolExecution::Local => "tool-segment-local",
            grapt_types::ToolExecution::ProviderHosted => "tool-segment-hosted",
        });
        let store = store();
        let clock = FrozenClock;
        let ids = CountingIds::default();
        let mut owner = opened(&scratch, &store.handle(), &clock, &ids, "tool-segment").await?;
        let call = ToolCallId::new("segment-call").ok_or("call")?;
        let fact = DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call,
                tool: "shell".into(),
                input: r#"{"command":"echo fixture"}"#.into(),
                execution,
                state: AdapterState::none(),
            }),
        };
        let fault = store
            .handle()
            .exclusive(|inbox| {
                commit_fault::CommitFault::install(
                    inbox.store_mut(),
                    rusqlite::hooks::Action::SQLITE_INSERT,
                    "event",
                    0,
                )
            })
            .await??;
        assert!(owner.commit(fact.clone()).await.is_err());
        let refused = rows(&store.handle()).await;
        assert!(!refused
            .iter()
            .any(|(_, kind, _)| kind.starts_with("session.tool.input.started.")));
        assert!(!refused
            .iter()
            .any(|(_, kind, _)| kind == "session.content.appended.1"));
        assert!(
            owner.sink.notices.is_empty(),
            "a failed segment cannot publish content"
        );
        assert_eq!(owner.state.next_ordinal(), ContentOrdinal::FIRST);
        drop(fault);
        let commits = Arc::new(Commits::default());
        let executor = commits.clone();
        store
            .handle()
            .exclusive(move |inbox| {
                inbox.store_mut().install_commit_executor(executor);
            })
            .await?;
        owner.commit(fact).await?;
        assert_eq!(
            commits.0.load(Ordering::SeqCst),
            1,
            "one tool input is one intent transaction"
        );
        let committed = rows(&store.handle()).await;
        let identity = committed
            .iter()
            .position(|(_, kind, _)| kind.starts_with("session.tool.input.started."))
            .ok_or("tool identity")?;
        assert_eq!(committed[identity].1, "session.tool.input.started.2");
        let decoded = grapt_store::event::session_tool_identity::decode(2, &committed[identity].2)?;
        assert_eq!(decoded.execution, execution);
        assert_eq!(decoded.tool.as_str(), "shell");
        assert_eq!(committed[identity + 1].1, "session.content.appended.1");
        assert_eq!(owner.sink.notices.len(), 1);
        // CoordinateSink queries the committed event after the writer job and
        // transaction have both completed.
        assert_eq!(owner.sink.notices[0].1["item"]["ordinal"], 0);
    }
    Ok(())
}

#[tokio::test]
async fn text_and_replay_remain_atomic_when_the_commit_is_vetoed(
) -> Result<(), Box<dyn std::error::Error>> {
    for refuse in [false, true] {
        let scratch = Scratch::new("text-replay");
        let store = store();
        let clock = FrozenClock;
        let ids = CountingIds::default();
        let mut owner = DurableAttemptOwner::elect(
            store.handle(),
            scratch.artifacts(),
            &clock,
            &ids,
            RecordingSink::default(),
            session(),
            step(1),
            None,
        )
        .await?;
        owner
            .commit(DurableFact::AttemptStarted {
                attempt: attempt("text-replay"),
            })
            .await?;
        owner.commit(text_opened(0)).await?;
        owner.commit(text_delta(0, "cited text")).await?;
        let (_fault, commits) = counted_commits(&store.handle(), refuse).await?;
        let result = owner
            .commit(DurableFact::Fragment {
                fragment: Box::new(AttemptFragment::TextClosed {
                    block: BlockOrdinal::new(0),
                    state: AdapterState::retain("native cited text replay")?,
                }),
            })
            .await;
        assert_eq!(result.is_err(), refuse);
        let content: Vec<_> = rows(&store.handle())
            .await
            .into_iter()
            .filter(|(_, kind, _)| kind == "session.content.appended.1")
            .collect();
        assert_eq!(content.len(), if refuse { 0 } else { 2 });
        assert_eq!(
            commits.0.load(Ordering::SeqCst),
            1,
            "text and replay share one transaction"
        );
        if !refuse {
            assert!(content
                .iter()
                .any(|(_, _, value)| value["item"]["kind"] == "opaque"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn reasoning_and_opaque_replay_close_in_one_atomic_segment(
) -> Result<(), Box<dyn std::error::Error>> {
    for (refuse, visible) in [(false, false), (true, false), (false, true), (true, true)] {
        assert_reasoning_segment(refuse, visible).await?;
    }
    Ok(())
}

/// Commit a closed text block ahead of the reasoning.
async fn visible_prefix(
    owner: &mut DurableAttemptOwner<'_, FilesystemArtifactStore, CoordinateSink>,
) -> Result<(), crate::owner::OwnerError> {
    owner.commit(text_opened(0)).await?;
    owner.commit(text_delta(0, "visible prefix")).await?;
    owner.commit(text_closed(0)).await
}

async fn assert_reasoning_segment(
    refuse: bool,
    visible: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = Scratch::new(if refuse {
        "reasoning-segment-refused"
    } else {
        "reasoning-segment"
    });
    let store = store();
    let clock = FrozenClock;
    let ids = CountingIds::default();
    let mut owner = opened(&scratch, &store.handle(), &clock, &ids, "reasoning-segment").await?;
    let (block, contents_before, ordinal_before) =
        prepare_reasoning_block(&mut owner, &store.handle(), visible).await?;
    let notices_before = owner.sink.notices.len();
    let (_fault, commits) = counted_commits(&store.handle(), refuse).await?;
    let result = owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ReasoningClosed {
                block: BlockOrdinal::new(block),
                state: AdapterState::retain("opaque fixture replay")?,
            }),
        })
        .await;
    let result = if visible {
        result
    } else {
        result?;
        assert_eq!(
            owner.held.prefix.len(),
            1,
            "invisible reasoning must remain retryable"
        );
        owner.commit_held().await
    };
    assert_eq!(result.is_err(), refuse);
    let contents = content_events(&store.handle()).await;
    if refuse {
        assert!(
            contents.len() == contents_before,
            "replay refusal must roll prose back too"
        );
        assert_eq!(owner.sink.notices.len(), notices_before);
        assert_eq!(owner.state.next_ordinal(), ordinal_before);
        assert_eq!(
            commits.0.load(Ordering::SeqCst),
            1,
            "the injected commit veto was attempted"
        );
    } else {
        assert_eq!(commits.0.load(Ordering::SeqCst), 1);
        assert_eq!(contents.len(), contents_before + 2);
        let contents = &contents[contents_before..];
        assert_eq!(contents[0].2["item"]["kind"], "reasoning");
        assert_eq!(contents[1].2["item"]["kind"], "opaque");
        assert_eq!(contents[0].2["item"]["ordinal"], ordinal_before.value());
        assert_eq!(contents[1].2["item"]["ordinal"], ordinal_before.value() + 1);
        assert_eq!(owner.sink.notices.len(), notices_before + 2);
    }
    Ok(())
}

async fn prepare_reasoning_block(
    owner: &mut DurableAttemptOwner<'_, FilesystemArtifactStore, CoordinateSink>,
    store: &InboxGateway,
    visible: bool,
) -> Result<(u32, usize, ContentOrdinal), crate::owner::OwnerError> {
    if visible {
        visible_prefix(owner).await?;
    }
    let contents_before = content_events(store).await.len();
    let ordinal_before = owner.state.next_ordinal();
    let block = u32::from(visible);
    owner.commit(reasoning_opened(block)).await?;
    owner
        .commit(reasoning_delta(block, "reasoning text"))
        .await?;
    Ok((block, contents_before, ordinal_before))
}

async fn content_events(store: &InboxGateway) -> Vec<(u64, String, serde_json::Value)> {
    rows(store)
        .await
        .into_iter()
        .filter(|(_, kind, _)| kind == "session.content.appended.1")
        .collect()
}

#[tokio::test]
async fn a_blocked_checkpoint_cannot_lose_committed_tool_input_owner_state(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = Scratch::new("tool-reader-segment");
    std::fs::create_dir_all(&scratch.0)?;
    let path = scratch.0.join("store.db");
    let store = InboxGatewayOwner::start(
        EventStore::open(&path, "tool-reader")?,
        GatewayConfig::default(),
    )?;
    let clock = FrozenClock;
    let ids = CountingIds::default();
    let mut owner = opened(&scratch, &store.handle(), &clock, &ids, "tool-reader").await?;
    let reader = rusqlite::Connection::open(&path)?;
    reader.execute_batch("BEGIN; SELECT * FROM event")?;
    store
        .handle()
        .exclusive(|inbox| {
            inbox
                .store()
                .connection()
                .busy_timeout(std::time::Duration::ZERO)
        })
        .await??;
    let call = ToolCallId::new("reader-call").ok_or("call")?;
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call,
                tool: "shell".into(),
                input: r#"{"command":"echo reader"}"#.into(),
                execution: grapt_types::ToolExecution::Local,
                state: AdapterState::none(),
            }),
        })
        .await?;
    assert_ne!(owner.state.next_ordinal(), ContentOrdinal::FIRST);
    assert_eq!(owner.sink.notices.len(), 1);
    let old: i64 = reader.query_row(
        "SELECT COUNT(*) FROM event WHERE type='session.content.appended.1'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(old, 0);
    let committed = content_events(&store.handle()).await;
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].2["item"]["ordinal"], 0);
    reader.execute_batch("COMMIT")?;
    drop(store.close().await?);
    Ok(())
}

#[tokio::test]
async fn projected_tool_call_commits_canonical_identity_and_projection_atomically(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};
    use std::collections::BTreeMap;

    let scratch = Scratch::new("projected-tool-call");
    let store = store();
    let clock = FrozenClock;
    let ids = CountingIds::default();
    let pin = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh);
    let projector = crate::CallProjector::new(
        pin,
        BTreeMap::from([
            ("Edit".to_owned(), "edit".to_owned()),
            ("Read".to_owned(), "read".to_owned()),
        ]),
    );
    let mut owner = opened(&scratch, &store.handle(), &clock, &ids, "proj-attempt")
        .await?
        .with_call_projector(projector);
    let commits = Arc::new(Commits::default());
    let executor = commits.clone();
    store
        .handle()
        .exclusive(move |inbox| {
            inbox.store_mut().install_commit_executor(executor);
        })
        .await?;
    let call = ToolCallId::new("call_proj_atomic").ok_or("call")?;
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call: call.clone(),
                tool: "Edit".into(),
                input: r#"{"file_path":"src/lib.rs","old_string":"a","new_string":"b"}"#.into(),
                execution: grapt_types::ToolExecution::Local,
                state: AdapterState::none(),
            }),
        })
        .await?;
    assert_eq!(
        commits.0.load(Ordering::SeqCst),
        1,
        "identity, projection, and content capture must commit in one governed transaction"
    );
    let committed = rows(&store.handle()).await;
    let id_idx = committed
        .iter()
        .position(|(_, kind, _)| kind == "session.tool.input.started.2")
        .ok_or("missing session.tool.input.started.2")?;
    let decoded_id = grapt_store::event::session_tool_identity::decode(2, &committed[id_idx].2)?;
    assert_eq!(decoded_id.tool.as_str(), "edit");
    assert_eq!(decoded_id.call, call);

    assert_eq!(committed[id_idx + 1].1, "session.tool.call.projected.1");
    let decoded_proj =
        grapt_store::event::session_tool_projection::decode(1, &committed[id_idx + 1].2)?;
    assert_eq!(decoded_proj.session, decoded_id.session);
    assert_eq!(decoded_proj.message, decoded_id.message);
    assert_eq!(decoded_proj.call, call);
    assert_eq!(decoded_proj.lens, pin);
    assert_eq!(decoded_proj.wire_tool.as_str(), "Edit");
    assert_eq!(decoded_proj.canonical.as_str(), "edit");
    assert_eq!(committed[id_idx + 2].1, "session.content.appended.1");
    drop(store.close().await?);
    Ok(())
}

#[tokio::test]
async fn canonical_call_projector_writes_zero_projection_rows(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::tool_lens::{HostShell, LensPin};
    use std::collections::BTreeMap;

    let scratch = Scratch::new("canonical-zero-proj");
    let store = store();
    let clock = FrozenClock;
    let ids = CountingIds::default();
    let projector = crate::CallProjector::new(
        LensPin::canonical_current(HostShell::PosixSh),
        BTreeMap::from([("edit".to_owned(), "edit".to_owned())]),
    );
    let mut owner = opened(&scratch, &store.handle(), &clock, &ids, "proj-attempt")
        .await?
        .with_call_projector(projector);
    let call = ToolCallId::new("call_canon_zero").ok_or("call")?;
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call,
                tool: "edit".into(),
                input: r#"{"path":"src/lib.rs"}"#.into(),
                execution: grapt_types::ToolExecution::Local,
                state: AdapterState::none(),
            }),
        })
        .await?;
    let committed = rows(&store.handle()).await;
    assert!(
        committed
            .iter()
            .any(|(_, kind, _)| kind == "session.tool.input.started.2"),
        "canonical identity must commit"
    );
    assert!(
        !committed
            .iter()
            .any(|(_, kind, _)| kind == "session.tool.call.projected.1"),
        "unrenamed canonical lens must write zero projection rows"
    );
    drop(store.close().await?);
    Ok(())
}

#[tokio::test]
async fn dynamic_call_projector_invokes_observer_when_projection_commits(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    let scratch = Scratch::new("dynamic-proj-observer");
    let store = store();
    let clock = FrozenClock;
    let ids = CountingIds::default();
    let observed = Arc::new(AtomicU64::new(0));
    let pin = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh);
    let projector = crate::CallProjector::dynamic(
        Arc::new(move || {
            (
                pin,
                BTreeMap::from([("Read".to_owned(), "read".to_owned())]),
            )
        }),
        Some(Arc::new({
            let observed = Arc::clone(&observed);
            move || {
                observed.fetch_add(1, Ordering::Relaxed);
            }
        })),
    );
    let mut owner = opened(&scratch, &store.handle(), &clock, &ids, "dyn-proj")
        .await?
        .with_call_projector(projector);
    let call = ToolCallId::new("call_dyn_proj").ok_or("call")?;
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call,
                tool: "Read".into(),
                input: r#"{"path":"README.md"}"#.into(),
                execution: grapt_types::ToolExecution::Local,
                state: AdapterState::none(),
            }),
        })
        .await?;
    assert_eq!(observed.load(Ordering::Relaxed), 1);
    drop(store.close().await?);
    Ok(())
}
