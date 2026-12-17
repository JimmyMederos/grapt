//! A failed oversized input does not keep later short inputs from fitting:
//! later requests name it by a notice, the current input stays exact, and
//! durable history keeps it whole, across restart.
use super::*;

/// The input of the reproduction: 16,006 ASCII bytes under a 58K window.
const LARGE: usize = 16_006;

fn id(text: &str) -> Result<MessageId, String> {
    text.parse()
        .map_err(|error: grapt_types::IdError| error.to_string())
}

/// A created Session, which executions can be recorded against.
fn created_session(fixture: &Fixture) -> Result<SessionId, String> {
    let seed = grapt_session::SessionSeed::new(
        ProjectId::new("prj_failed_inputs").ok_or("project")?,
        "/work/failed-inputs",
        "failed-inputs",
    )
    .map_err(|error| error.to_string())?;
    fixture.on_writer(move |inbox| {
        let minting = CountingIds(AtomicU64::new(0x7300_0000));
        let authorities = grapt_types::DeterministicAuthorities::new(&FixedClock, &minting);
        grapt_session::create_session(inbox.store_mut(), &authorities, &seed, &mut [])
            .map(|created| created.session)
            .map_err(|error| error.to_string())
    })?
}

fn continuation(
    gateway: InboxGateway,
    artifacts: Arc<FilesystemArtifactStore>,
    session: &SessionId,
    input: &str,
) -> Result<DurableContinuation, String> {
    Ok(DurableContinuation::new(
        gateway,
        artifacts,
        session.clone(),
        id(input)?,
    ))
}

/// Begins and fails one execution after the inputs promoted so far, with no
/// assistant response, as a turn refused for its size ends.
fn fail_execution(fixture: &Fixture, session: &SessionId, execution: &str) -> Result<(), String> {
    let execution = grapt_types::ExecutionId::new(execution).ok_or("execution")?;
    let session = session.clone();
    fixture.on_writer(move |inbox| {
        let minting = CountingIds(AtomicU64::new(0x7400_0000));
        let authorities = grapt_types::DeterministicAuthorities::new(&FixedClock, &minting);
        grapt_session::execution::begin(inbox.store_mut(), &authorities, &session, &execution)
            .and_then(|_| {
                grapt_session::execution::settle_failed(
                    inbox.store_mut(),
                    &authorities,
                    &session,
                    &execution,
                    grapt_session::execution::Failure::Generic,
                )
            })
            .map(drop)
            .map_err(|error| error.to_string())
    })?
}

fn users(input: &[CodexInputItem]) -> Vec<&str> {
    input
        .iter()
        .filter_map(|item| match item {
            CodexInputItem::Message(message) if message.role == MessageRole::User => {
                Some(message.content.as_str())
            }
            _ => None,
        })
        .collect()
}

/// On a created Session: the task, then `large` bytes whose turn failed when
/// `failed`, then a short follow-up. Returns the Session and the large text.
fn history(fixture: &Fixture, large: usize, failed: bool) -> Result<(SessionId, String), String> {
    let session = created_session(fixture)?;
    let gateway = fixture.inbox()?.clone();
    promote_test_input(&gateway, &session, &id("msg_fo_task")?, "start the task")?;
    let text = "a".repeat(large);
    promote_test_input(&gateway, &session, &id("msg_fo_large")?, &text)?;
    if failed {
        fail_execution(fixture, &session, "exe_fo_large")?;
    }
    promote_test_input(
        &gateway,
        &session,
        &id("msg_fo_follow")?,
        "a short follow-up",
    )?;
    Ok((session, text))
}

/// The follow-up's request: the task and the follow-up exact, the failed
/// input named by a notice that says how to read it back.
fn assert_named(continuation: &DurableContinuation, large: &str) -> Result<(), String> {
    let input = continuation.request_input("a short follow-up", false)?;
    let users = users(&input);
    assert_eq!(users.first(), Some(&"start the task"), "{users:?}");
    assert_eq!(
        users.last(),
        Some(&"a short follow-up"),
        "the current input lost its place"
    );
    assert!(
        !users.iter().any(|user| user.contains(large)),
        "the failed oversized input was resent"
    );
    let notice = users
        .iter()
        .find(|user| user.contains("msg_fo_large"))
        .ok_or("no notice names the omitted input")?;
    assert!(
        notice.contains(&format!("({LARGE} bytes)"))
            && notice.contains("read_history({\"message\":\"msg_fo_large\"})"),
        "{notice}"
    );
    Ok(())
}

#[test]
fn a_failed_oversized_input_is_named_not_resent_and_survives_restart() -> Result<(), String> {
    let mut fixture = Fixture::new("failed-oversized")?;
    let (session, large) = history(&fixture, LARGE, true)?;
    let (gateway, artifacts) = (fixture.inbox()?.clone(), Arc::clone(fixture.artifacts()?));
    let follow = continuation(
        gateway.clone(),
        artifacts.clone(),
        &session,
        "msg_fo_follow",
    )?;
    assert_named(&follow, &large)?;
    // Durable history keeps the input whole, and a retry of that input
    // itself still sends it exactly.
    let retry = continuation(gateway, artifacts, &session, "msg_fo_large")?;
    assert!(users(&retry.request_input(&large, false)?).contains(&large.as_str()));
    let stored_session = session.clone();
    let stored = fixture.on_writer(move |inbox| {
        inbox
            .promoted_input(&stored_session, &id("msg_fo_large")?)
            .map(|input| input.text.len())
            .map_err(|error| error.to_string())
    })??;
    assert_eq!(stored, LARGE);
    drop((follow, retry));
    fixture.close();
    let store = EventStore::open(&fixture.database, "d2a-continuation")
        .map_err(|error| error.to_string())?;
    let reopened = FixtureGateway::start(store)?;
    let artifacts = Arc::new(open_artifacts(&fixture.artifact_root)?);
    let follow = continuation(
        reopened.gateway.clone(),
        artifacts,
        &session,
        "msg_fo_follow",
    )?;
    assert_named(&follow, &large)
}

/// Only a failed turn's input past the bound is named: an oversized input
/// still awaiting its turn, and a short failed one, are resent exactly.
#[test]
fn only_a_failed_input_past_the_bound_is_named() -> Result<(), String> {
    for (label, size, failed) in [("queued", LARGE, false), ("short", 8 * 1024, true)] {
        let fixture = Fixture::new(label)?;
        let (session, large) = history(&fixture, size, failed)?;
        let input = continuation(
            fixture.inbox()?.clone(),
            Arc::clone(fixture.artifacts()?),
            &session,
            "msg_fo_follow",
        )?
        .request_input("a short follow-up", false)?;
        assert_eq!(
            users(&input),
            vec!["start the task", large.as_str(), "a short follow-up"],
            "{label}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_only_response_keeps_its_large_input_after_failure() -> Result<(), String> {
    let mut fixture = Fixture::new("failed-tool-only")?;
    fixture.session = created_session(&fixture)?;
    let large = "t".repeat(LARGE);
    promote_test_input(fixture.inbox()?, &fixture.session, &fixture.input, &large)?;
    settled_step(&fixture, 1, 1, "call_only").await?;
    fail_execution(&fixture, &fixture.session, "exe_tool_only")?;
    let next = id("msg_next")?;
    promote_test_input(fixture.inbox()?, &fixture.session, &next, "next")?;
    let items = fixture.continuation(next)?.request_input("next", false)?;
    assert_eq!(users(&items), [large.as_str(), "next"]);
    Ok(())
}

#[test]
fn batched_steers_and_image_receipts_are_omitted_together() -> Result<(), String> {
    let mut fixture = Fixture::new("failed-steers")?;
    fixture.session = created_session(&fixture)?;
    let session = fixture.session.clone();
    let receipt = serde_json::json!({"kind":"secode-image-v1","data":"A".repeat(9000),
        "mime":"image/png","width":64,"height":64,"detail":"high"})
    .to_string();
    let (image, _) = fixture.capture_output(receipt.as_bytes())?;
    fixture.on_writer(move |inbox| -> Result<(), String> {
        for (name, text, images) in [
            ("first", "s".repeat(LARGE), vec![]),
            ("second", "look".into(), vec![image]),
        ] {
            let input = id(&format!("msg_{name}"))?;
            let event = |kind: &str| {
                format!("evt_{kind}_{name}")
                    .parse::<EventId>()
                    .map_err(|e| e.to_string())
            };
            inbox
                .admit_with_images(
                    AdmitRequest {
                        event_id: &event("admit")?,
                        session: &session,
                        input: &input,
                        text: &text,
                        delivery: DeliveryMode::Steer,
                        resume: true,
                        created_ms: 1234,
                    },
                    &images,
                )
                .map_err(|e| e.to_string())?;
            let promoted = event("promote")?;
            inbox
                .promote_next(
                    &session,
                    PromoteScope::Steer,
                    &mut || promoted.clone(),
                    1234,
                )
                .map_err(|e| e.to_string())?
                .ok_or("missing steer")?;
        }
        Ok(())
    })??;
    fail_execution(&fixture, &fixture.session, "exe_steers")?;
    let next = id("msg_next")?;
    promote_test_input(fixture.inbox()?, &fixture.session, &next, "next")?;
    let items = fixture.continuation(next)?.request_input("next", false)?;
    let texts = users(&items);
    assert_eq!(texts.len(), 3);
    assert!(texts[0].contains("msg_first") && texts[0].len() < 1024);
    assert!(texts[1].contains("msg_second") && texts[1].contains("omits image metadata"));
    assert_eq!(texts[2], "next");
    assert!(!items
        .iter()
        .any(|item| matches!(item, CodexInputItem::ImageUser { .. })));
    Ok(())
}

#[test]
fn legacy_facts_quote_the_notice_instead_of_the_failed_input() -> Result<(), String> {
    let mut fixture = Fixture::new("failed-legacy")?;
    fixture.session = history(&fixture, LARGE, true)?.0;
    let items = on_fixture(&fixture, |inbox, artifacts, session| -> Result<_, String> {
        let next = id("msg_fo_follow")?;
        let until = inbox
            .promoted_input(session, &next)
            .map_err(|e| e.to_string())?
            .seq;
        Ok(crate::continuation::retained_users::prefix(
            inbox,
            artifacts,
            &EngineToolOutputHost,
            (session, &next),
            EventSeq::new(until),
            false,
        )?)
    })??;
    let facts = users(&items).join("");
    assert!(facts.contains("msg_fo_large") && facts.contains("read_history"));
    assert!(!facts.contains(&"a".repeat(1024)));
    Ok(())
}

fn record_terminal(
    fixture: &Fixture,
    session: &SessionId,
    exe_id: &str,
    seed: u64,
    notice: bool,
    failure: Option<grapt_session::execution::Failure>,
) -> Result<(), String> {
    let exe = grapt_types::ExecutionId::new(exe_id).ok_or("exe")?;
    let s_clone = session.clone();
    fixture
        .on_writer(move |inbox| {
            let minting = CountingIds(AtomicU64::new(seed));
            let authorities = grapt_types::DeterministicAuthorities::new(&FixedClock, &minting);
            grapt_session::execution::begin(inbox.store_mut(), &authorities, &s_clone, &exe)?;
            if notice {
                grapt_session::notice::record_compaction_failed(
                    inbox.store_mut(),
                    &authorities,
                    &s_clone,
                    &exe,
                )
                .map_err(|_| grapt_session::execution::ExecutionError::InvalidObservation)?;
            }
            match failure {
                Some(failure) => grapt_session::execution::settle_failed(
                    inbox.store_mut(),
                    &authorities,
                    &s_clone,
                    &exe,
                    failure,
                ),
                None => grapt_session::execution::settle(
                    inbox.store_mut(),
                    &authorities,
                    &s_clone,
                    &exe,
                    grapt_session::execution::Outcome::Succeeded,
                ),
            }?;
            Ok::<_, grapt_session::execution::ExecutionError>(())
        })?
        .map_err(|e| e.to_string())
}

fn recovery_needed(fixture: &Fixture, msg: &str) -> Result<bool, String> {
    let current = id(msg)?;
    on_fixture(fixture, move |inbox, _, session| {
        crate::continuation::user_input::durable_trim_recovery_needed(inbox, session, &current)
            .map_err(|e| e.to_string())
    })?
}

#[test]
fn durable_trim_recovery_tracks_unusable_summary_did_not_fit_and_malformed_terminals(
) -> Result<(), String> {
    use grapt_session::execution::{CompactionRecovery, Failure};
    let mut fixture = Fixture::new("durable-trim-recovery")?;
    let session = created_session(&fixture)?;
    fixture.session = session.clone();
    let gateway = fixture.inbox()?.clone();
    promote_test_input(&gateway, &session, &id("msg_dt_seed")?, "seed task")?;
    let large = "z".repeat(LARGE);
    promote_test_input(&gateway, &session, &id("msg_dt_big")?, &large)?;
    record_terminal(
        &fixture,
        &session,
        "exe_dt_unusable",
        0x7500_0000,
        true,
        Some(Failure::CompactionRecovery(CompactionRecovery::NoProgress)),
    )?;
    promote_test_input(&gateway, &session, &id("msg_dt_follow")?, "follow")?;
    assert!(recovery_needed(&fixture, "msg_dt_follow")?);
    let (trimmable_len, has_large) = on_fixture(
        &fixture,
        move |inbox, artifacts, session| -> Result<_, String> {
            let current = id("msg_dt_follow")?;
            let config = RequestContextConfig {
                artifacts,
                session,
                input: &current,
                redeemer: None,
                compatible_reasoning: grapt_provider::CompatibleReasoningReplay::None,
                summary_floor: None,
                background: None,
            };
            let (items, _, _, trimmable) = request_context::request_with_instructions_recovery(
                &config,
                &EngineToolOutputHost,
                inbox,
                "follow",
                false,
                &[],
            )
            .map_err(|e| e.to_string())?;
            Ok((
                trimmable.len(),
                users(&items).iter().any(|t| t.contains(&large)),
            ))
        },
    )??;
    assert_eq!(trimmable_len, 1);
    assert!(has_large);

    record_terminal(&fixture, &session, "exe_dt_ok", 0x7600_0000, false, None)?;
    promote_test_input(&gateway, &session, &id("msg_dt_after")?, "after")?;
    assert!(!recovery_needed(&fixture, "msg_dt_after")?);

    record_terminal(
        &fixture,
        &session,
        "exe_dt_fit",
        0x7700_0000,
        false,
        Some(Failure::CompactionRecovery(CompactionRecovery::DidNotFit)),
    )?;
    promote_test_input(&gateway, &session, &id("msg_dt_after_fit")?, "after fit")?;
    assert!(recovery_needed(&fixture, "msg_dt_after_fit")?);

    rusqlite::Connection::open(&fixture.database)
        .map_err(|e| e.to_string())?
        .execute(
            "UPDATE event SET data = '{not-json' WHERE aggregate_id = ?1 AND type = 'session.execution.failed.1' AND seq = (SELECT max(seq) FROM event WHERE aggregate_id = ?1 AND type = 'session.execution.failed.1')",
            [session.as_str()],
        )
        .map_err(|e| e.to_string())?;
    assert!(recovery_needed(&fixture, "msg_dt_after_fit").is_err());
    // Semantically malformed terminal (valid JSON missing sessionID/error) must also fail closed.
    rusqlite::Connection::open(&fixture.database)
        .map_err(|e| e.to_string())?
        .execute(
            r#"UPDATE event SET data = '{"executionID":"exe_example"}' WHERE aggregate_id = ?1 AND type = 'session.execution.failed.1' AND seq = (SELECT max(seq) FROM event WHERE aggregate_id = ?1 AND type = 'session.execution.failed.1')"#,
            [session.as_str()],
        )
        .map_err(|e| e.to_string())?;
    assert!(recovery_needed(&fixture, "msg_dt_after_fit").is_err());
    Ok(())
}
