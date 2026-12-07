use super::*;
use grapt_types::ContextWindowId;
use grapt_types::{IdToken, InstructionKey};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

mod server;
use server::{rust_reply, serve, Script};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Default)]
struct Ids(AtomicUsize);
impl IdAuthority for Ids {
    fn mint(&self) -> IdToken {
        IdToken::new(format!("scc{:012x}", self.0.fetch_add(1, Ordering::SeqCst)))
            .unwrap_or_else(|| panic!("fixture id invalid"))
    }
}

pub(super) fn commit_window(
    gateway: &InboxGateway,
    session: &SessionId,
    generation: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::{
        ArtifactDigest, ArtifactId, ArtifactRef, CompactionDescriptor, CompactionDescriptorParts,
        CompactionId, CompactionSummary, CompactionTrigger, ContextEpoch, NextRequestRef,
        RetainedHistory, RetentionPolicyVersion, StepNumber,
    };
    let artifact = ArtifactRef::new(
        ArtifactId::new("scc-resume-reference").ok_or("artifact")?,
        12,
        ArtifactDigest::new("fixture-reference").ok_or("digest")?,
    );
    let descriptor = CompactionDescriptor::new(CompactionDescriptorParts {
        id: CompactionId::new(format!("scc-resume-compaction-{generation}")).ok_or("compaction")?,
        source_session: session.clone(),
        source_epoch: ContextEpoch::new(generation.checked_sub(1).ok_or("generation")?),
        target_window: ContextWindowId::new(format!("scc-resume-window-{generation}"))
            .ok_or("window")?,
        target_epoch: ContextEpoch::new(generation),
        trigger: CompactionTrigger::ContextOverflow,
        retention_policy: RetentionPolicyVersion::new("fixture").ok_or("policy")?,
        summary: CompactionSummary::ClientReadable {
            artifact: artifact.clone(),
        },
        retained: RetainedHistory::DeterministicSelection {
            descriptor: artifact.clone(),
        },
        baseline: artifact.clone(),
        next_request: NextRequestRef::new(StepNumber::new(1).ok_or("step")?, artifact),
    })
    .map_err(|e| format!("{e:?}"))?;
    let event: grapt_types::EventId = format!("evt_scc_resume_window_{generation}").parse()?;
    let aggregate = grapt_store::AggregateId::Session(session.clone());
    crate::dogfood::read_projection::blocking(|| {
        gateway.exclusive_blocking(
            move |inbox| -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                inbox.store_mut().elect_writer(&aggregate)?;
                let writer = inbox.store().fencing_token(&aggregate)?;
                let tx = inbox.store_mut().governed_transaction()?;
                grapt_store::compaction::record(
                    &tx,
                    &event,
                    writer,
                    2,
                    grapt_store::compaction::CompactionAttempt::Settled(&descriptor),
                    &mut [],
                )?;
                tx.commit()?.discard();
                Ok(())
            },
        )
    })?
    .map_err(|error| error as Box<dyn std::error::Error>)
}

#[tokio::test]
async fn rust_continuity_reaches_the_consumer_without_running_recovery_commands(
) -> Result<(), Box<dyn std::error::Error>> {
    exercise(&[
        "rust-ready",
        "rust-needs-read",
        "rust-integrity-blocked",
        "rust-unreadable",
        "rust-principal-change",
        "rust-position",
        "rust-wrong-project",
        "rust-wrong-agent",
        "rust-preview",
        "rust-missing-session",
        "rust-null-session",
        "rust-false-ready",
        "rust-unreadable-message",
        "rust-error",
    ])
    .await
}

#[tokio::test]
async fn scc_resume_uses_real_registry_required_reads_once_and_rebind_clears_cursor(
) -> Result<(), Box<dyn std::error::Error>> {
    exercise(&[
        "good",
        "wrong",
        "rebind-during-io",
        "incomplete",
        "incognito",
        "v2-omitted-reads",
    ])
    .await
}

#[tokio::test]
async fn resume_after_legacy_five_second_budget_is_admitted(
) -> Result<(), Box<dyn std::error::Error>> {
    exercise(&["slow"]).await
}

/// One Session bound to StateEngine, resuming through a live registry whose
/// server is the fixture script.
struct Wired {
    resume: ResumeContext,
    custody: Arc<Mutex<SessionCapabilities>>,
    inbox: InboxGateway,
    session: SessionId,
    calls: Arc<AtomicUsize>,
    registry: Arc<McpRegistry>,
    peer: tokio::task::JoinHandle<Result<(), String>>,
    _gateway: crate::dogfood::test_gateway::TestGateway,
}

/// The real door notice a `shout-` mode's first answer carries.
fn shout(mode: &str) -> TestResult<Option<String>> {
    if !mode.starts_with("shout-") {
        return Ok(None);
    }
    let state = if mode.contains("unreadable") {
        "unreadable"
    } else {
        "behind"
    };
    let refusal = mode.ends_with("refusal");
    let fixture = super::reply::real_shouts()
        .into_iter()
        .find(|fixture| {
            fixture["state"] == state && fixture["answer"].get("refusal").is_some() == refusal
        })
        .ok_or("real shout variant is absent")?;
    Ok(Some(
        fixture["text"]
            .as_str()
            .ok_or("real shout text")?
            .to_owned(),
    ))
}

async fn wire(
    mode: &str,
    session: &str,
    directory: &str,
    resume_delay: Duration,
) -> TestResult<Wired> {
    let mut store = grapt_store::EventStore::open_in_memory()?;
    let session: SessionId = session.parse()?;
    let key = InstructionKey::new("stateengine-identity").ok_or("key")?;
    InstructionService::put_entry(
        &mut store,
        &session,
        &key,
        if mode == "incognito" {
            r#"{"scope":"incognito"}"#
        } else {
            r#"{"scope":"project","project_id":"fixture","agent_id":"agt_fixture"}"#
        },
        1,
    )?;
    let gateway_fixture = crate::dogfood::test_gateway::TestGateway::start(store)?;
    let inbox = gateway_fixture.gateway();
    let custody = Arc::new(Mutex::new(SessionCapabilities::default()));
    custody
        .lock()
        .map_err(|_| "custody")?
        .put(session.clone(), "SCC_CAPABILITY")?;
    let registry = Arc::new(crate::dogfood::mcp::registry(std::sync::Arc::new(
        grapt_store::SystemClock,
    ))?);
    let calls = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let client = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
    let (peer, _) = listener.accept().await?;
    let peer = tokio::spawn(serve(
        peer,
        Script {
            calls: Arc::clone(&calls),
            mode: mode.to_owned(),
            resume_delay,
            shout: shout(mode)?,
            rebind: (mode == "rebind-during-io").then(|| (Arc::clone(&custody), session.clone())),
        },
    ));
    let declaration = crate::dogfood::mcp::Declaration::Local {
        command: vec!["fixture".into()],
        cwd: directory.into(),
        environment: BTreeMap::new(),
        timeouts: crate::dogfood::mcp::McpTimeouts::default(),
    };
    registry
        .install_live_for_test(
            directory,
            "stateengine",
            declaration.clone(),
            client,
            "fixture",
        )
        .await;
    let declared = BTreeMap::from([("stateengine".to_owned(), declaration)]);
    let published = Arc::new(
        registry
            .with_status(directory, &declared, |entries| {
                crate::dogfood::mcp::tool_definitions(entries, &[])
            })
            .await,
    );
    let resume = ResumeContext::new(
        (
            session.clone(),
            AgentId::new("fixture").ok_or("agent")?,
            directory.into(),
        ),
        (inbox.clone(), Arc::clone(&custody), Arc::clone(&registry)),
        published,
        Arc::new(Ids::default()),
    );
    Ok(Wired {
        resume,
        custody,
        inbox,
        session,
        calls,
        registry,
        peer,
        _gateway: gateway_fixture,
    })
}

async fn exercise(modes: &[&str]) -> TestResult {
    for &mode in modes {
        let delay = if mode == "slow" {
            Duration::from_secs(6)
        } else {
            Duration::ZERO
        };
        let mut wired = wire(mode, "ses_scc_resume", "/scc-resume", delay).await?;
        assert_eq!(
            wired.resume.take_input(),
            Err(ContinuityUnavailable::Incomplete)
        );
        if mode.starts_with("rust-") {
            rust_mode(&mut wired, mode).await?;
        } else if matches!(
            mode,
            "incognito" | "incomplete" | "rebind-during-io" | "wrong"
        ) {
            refused(&mut wired, mode).await?;
        } else {
            accepted(&mut wired, mode).await?;
        }
        let Wired {
            resume,
            registry,
            peer,
            ..
        } = wired;
        drop(resume);
        drop(registry);
        tokio::time::timeout(Duration::from_secs(2), peer).await???;
    }
    Ok(())
}

/// Rust continuity reaches the model as admitted, makes no recovery call of
/// its own, and is refused whole when any part is not admissible.
async fn rust_mode(wired: &mut Wired, mode: &str) -> TestResult {
    let (resume, calls) = (&mut wired.resume, &wired.calls);
    let refused = !matches!(
        mode,
        "rust-ready" | "rust-needs-read" | "rust-principal-change" | "rust-position"
    );
    let result = resume.refresh().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "automatic recovery call");
    if refused {
        assert!(result.is_err(), "{mode}: required continuity must refuse");
        assert_eq!(resume.take_input(), Err(ContinuityUnavailable::Incomplete));
        assert!(wired
            .custody
            .lock()
            .map_err(|_| "custody")?
            .resumes
            .is_empty());
        return Ok(());
    }
    result.map_err(|error| error.to_string())?;
    let Some(CodexInputItem::Message(message)) =
        resume.take_input().map_err(|error| error.to_string())?
    else {
        return Err("Rust continuity did not reach model input".into());
    };
    assert!(!message.content.contains("SCC_CAPABILITY"));
    let admitted: Value =
        serde_json::from_str(message.content.lines().last().ok_or("context JSON")?)?;
    let expected = rust_reply(mode, 0);
    for key in [
        "principal",
        "complete",
        "resume_status",
        "required_reads",
        "omissions",
        "code_status",
    ] {
        assert_eq!(admitted.get(key), expected.get(key), "{mode}: {key}");
    }
    assert!(message.content.contains("\"complete\":false"));
    if mode == "rust-needs-read" {
        assert!(message.content.contains("msg_required"));
        assert!(message.content.contains("se resume --budget 1048576"));
        assert!(message.content.contains("\"needs_read\""));
    }
    resume.refresh().await.map_err(|error| error.to_string())?;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    if mode == "rust-principal-change" {
        commit_window(&wired.inbox, &wired.session, 1)?;
        assert_eq!(
            resume.refresh().await,
            Err(ContinuityUnavailable::Principal)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(resume.take_input(), Err(ContinuityUnavailable::Incomplete));
    } else if mode == "rust-position" {
        commit_window(&wired.inbox, &wired.session, 1)?;
        resume.refresh().await.map_err(|error| error.to_string())?;
        let Some(CodexInputItem::Message(message)) = resume.take_input()? else {
            return Err("refreshed Rust continuity absent".into());
        };
        let refreshed: Value =
            serde_json::from_str(message.content.lines().last().ok_or("context JSON")?)?;
        assert_eq!(refreshed["principal"], admitted["principal"]);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
    Ok(())
}

/// An incognito Session resumes nothing; an incomplete, rebound or foreign
/// handshake publishes nothing.
async fn refused(wired: &mut Wired, mode: &str) -> TestResult {
    let (resume, calls) = (&mut wired.resume, &wired.calls);
    match mode {
        "incognito" => {
            resume.refresh().await.map_err(|e| e.to_string())?;
            assert_eq!(resume.take_input(), Ok(None));
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
        "incomplete" | "rebind-during-io" => {
            let expected = if mode == "incomplete" {
                ContinuityUnavailable::Incomplete
            } else {
                ContinuityUnavailable::Rebound
            };
            assert_eq!(resume.refresh().await, Err(expected));
            assert_eq!(calls.load(Ordering::SeqCst), 3);
        }
        _ => {
            assert_eq!(
                resume.refresh().await,
                Err(ContinuityUnavailable::Principal)
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }
    assert!(wired
        .custody
        .lock()
        .map_err(|_| "custody")?
        .resumes
        .is_empty());
    if matches!(mode, "incomplete" | "rebind-during-io") {
        assert_eq!(
            wired.resume.take_input(),
            Err(ContinuityUnavailable::Incomplete)
        );
    }
    Ok(())
}

/// A completed resume reaches the model redacted and is reused until a new
/// window, a rebind or a lost capability calls for another.
async fn accepted(wired: &mut Wired, mode: &str) -> TestResult {
    let (resume, calls) = (&mut wired.resume, &wired.calls);
    resume.refresh().await.map_err(|e| e.to_string())?;
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let first = resume
        .take_input()
        .map_err(|e| e.to_string())?
        .ok_or("context")?;
    let CodexInputItem::Message(first) = first else {
        panic!("message")
    };
    assert!(first.content.contains("finish the admitted fixture task"));
    assert!(!first.content.contains("SCC_CURSOR"));
    assert!(!first.content.contains("SCC_CAPABILITY"));
    if mode.starts_with("shout-") {
        assert!(
            !first.content.contains("this MCP door"),
            "raw shout entered model context"
        );
    }
    resume.refresh().await.map_err(|e| e.to_string())?;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "ordinary request must reuse completed continuity"
    );
    commit_window(&wired.inbox, &wired.session, 1)?;
    resume.refresh().await.map_err(|e| e.to_string())?;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        4,
        "new context window requires delta resume"
    );
    resume.refresh().await.map_err(|e| e.to_string())?;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        4,
        "completed delta is reused in its window"
    );
    wired
        .custody
        .lock()
        .map_err(|_| "custody")?
        .put(wired.session.clone(), "SCC_CAPABILITY")?;
    resume.refresh().await.map_err(|e| e.to_string())?;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        5,
        "explicit rebind requires cold resume"
    );
    *wired.custody.lock().map_err(|_| "custody")? = SessionCapabilities::default();
    assert_eq!(
        resume.refresh().await,
        Err(ContinuityUnavailable::Capability)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    Ok(())
}

#[tokio::test]
async fn seat05_real_door_shouts_survive_the_ordinary_resume_path(
) -> Result<(), Box<dyn std::error::Error>> {
    exercise(&[
        "shout-behind",
        "shout-behind-refusal",
        "shout-unreadable",
        "shout-unreadable-refusal",
    ])
    .await
}

/// Time runs until the stalled call has started: the store read before it is
/// answered by the writer thread, which a paused clock would skip past. Then
/// the clock pauses and advances through the stall.
#[tokio::test]
async fn a_stalled_resume_returns_before_the_step_watchdog(
) -> Result<(), Box<dyn std::error::Error>> {
    let Wired {
        mut resume,
        calls,
        registry,
        peer,
        _gateway,
        ..
    } = wire(
        "good",
        "ses_deadline_fixture",
        "/deadline-fixture",
        Duration::from_secs(3600),
    )
    .await?;
    let watchdog = grapt_runtime::StepPolicy::ruled_default()?.no_progress_timeout();
    let before = tokio::time::Instant::now();
    let refresh = tokio::spawn(async move {
        let result =
            tokio::time::timeout(watchdog - Duration::from_secs(1), resume.refresh()).await;
        (result, before.elapsed(), resume)
    });
    let started = tokio::time::timeout(Duration::from_secs(10), async {
        while calls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    tokio::time::pause();
    let (result, elapsed, resume) = refresh.await?;
    assert!(started.is_ok(), "the real MCP call never started");
    drop(resume);
    drop(registry);
    peer.abort();
    let closed = peer.await;
    assert!(closed.is_err_and(|error| error.is_cancelled()));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the real MCP call must have started"
    );
    assert!(
        matches!(result, Ok(Err(ContinuityUnavailable::TimedOut { .. }))),
        "the Step watchdog would win over the sidecar: {result:?}"
    );
    assert!(elapsed < watchdog);
    Ok(())
}

#[tokio::test]
async fn evicted_checkpoints_keep_the_live_capability_principal_pinned() -> TestResult {
    let directory = "/scc-resume-cache";
    let wired = wire(
        "rust-cache",
        "ses_resume_cache_boot",
        directory,
        Duration::ZERO,
    )
    .await?;
    let ids = Arc::new(Ids::default());
    let mut sessions = Vec::new();
    for ordinal in 0..50 {
        let session: SessionId = format!("ses_resume_cache_{ordinal}").parse()?;
        let bound = session.clone();
        wired
            .inbox
            .exclusive(move |inbox| {
                let key = InstructionKey::new("stateengine-identity")
                    .ok_or_else(|| "fixture key".to_owned())?;
                InstructionService::put_entry(
                    inbox.store_mut(),
                    &bound,
                    &key,
                    r#"{"scope":"project","project_id":"fixture","agent_id":"agt_fixture"}"#,
                    1,
                )
                .map_err(|error| error.to_string())
            })
            .await??;
        wired
            .custody
            .lock()
            .map_err(|_| "custody")?
            .put(session.clone(), "SCC_CAPABILITY")?;
        let mut resume = ResumeContext::new(
            (
                session,
                AgentId::new("fixture").ok_or("agent")?,
                directory.into(),
            ),
            (
                wired.inbox.clone(),
                Arc::clone(&wired.custody),
                Arc::clone(&wired.registry),
            ),
            Arc::clone(&wired.resume.published),
            ids.clone(),
        );
        resume.refresh().await.map_err(|error| error.to_string())?;
        assert!(resume.take_input()?.is_some());
        sessions.push(resume);
    }
    let oldest = sessions.first_mut().ok_or("missing oldest session")?;
    // The fixture changes only the remote session ID, then restores it.
    assert_eq!(
        oldest.refresh().await,
        Err(ContinuityUnavailable::Principal)
    );
    oldest.refresh().await.map_err(|error| error.to_string())?;
    assert!(oldest.take_input()?.is_some());
    let newest = sessions.last_mut().ok_or("missing newest session")?;
    newest.refresh().await.map_err(|error| error.to_string())?;
    assert!(newest.take_input()?.is_some());
    assert_eq!(wired.calls.load(Ordering::SeqCst), 52);
    wired.peer.abort();
    Ok(())
}
