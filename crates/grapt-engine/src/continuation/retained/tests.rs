use super::*;
use grapt_types::{CompactionId, CompactionTrigger};

#[test]
fn scc_selection_rejects_corrupt_coordinates_before_history_lookup() -> Result<(), String> {
    let good = serde_json::json!({"session":"ses_scc_selection", "input":"msg_scc_selection",
        "compaction":"scc-selection", "from":1, "source_head":2});
    assert_eq!(Selection::decode(&good.to_string())?.encode(), good);
    for (field, value) in [
        ("session", serde_json::json!("msg_wrong_family")),
        ("input", serde_json::json!("ses_wrong_family")),
        ("compaction", serde_json::json!("x".repeat(257))),
        ("from", serde_json::json!(-1)),
        ("source_head", serde_json::Value::Null),
        ("extra", serde_json::json!(true)),
    ] {
        let mut bad = good.clone();
        bad[field] = value;
        assert!(
            Selection::decode(&bad.to_string()).is_err(),
            "accepted corrupt {field}"
        );
    }
    let diagnosed = Selection {
        session: "ses_scc_selection"
            .parse::<SessionId>()
            .map_err(|error| error.to_string())?,
        input: "msg_scc_selection"
            .parse::<MessageId>()
            .map_err(|error| error.to_string())?,
        compaction: CompactionId::new("scc-selection").ok_or("compaction")?,
        from: 1,
        source_head: 2,
        preserved_prefix_until: None,
        admission: Some(AdmissionDiagnosis {
            trigger: CompactionTrigger::PolicyThreshold,
            estimate_basis: "confirmed-prefix",
            estimate: 114_000,
            rebuilt_estimate: Some(22_000),
            budget: 128_000,
            removed_bytes: 80_000,
            retained_bytes: 34_000,
        }),
        server: None,
        summary_plan: None,
    }
    .encode();
    assert_eq!(
        Selection::decode(&diagnosed.to_string())?.encode(),
        diagnosed
    );
    let mut legacy = diagnosed.clone();
    legacy["admission"]
        .as_object_mut()
        .ok_or("diagnosed admission is not an object")?
        .remove("rebuiltEstimate");
    assert_eq!(Selection::decode(&legacy.to_string())?.encode(), legacy);
    for (field, value) in [
        ("trigger", serde_json::json!("guess")),
        ("estimateBasis", serde_json::json!("assumed")),
        ("estimate", serde_json::json!(-1)),
        ("rebuiltEstimate", serde_json::json!(-1)),
        ("budget", serde_json::Value::Null),
        ("removedBytes", serde_json::json!("many")),
        ("retainedBytes", serde_json::json!(-2)),
        ("extra", serde_json::json!(true)),
    ] {
        let mut bad = diagnosed.clone();
        bad["admission"][field] = value;
        assert!(
            Selection::decode(&bad.to_string()).is_err(),
            "accepted corrupt admission {field}"
        );
    }
    Ok(())
}

/// SC-CACHE-07: every summary plan round-trips on the
/// selection, a selection written before the field still decodes, and an
/// unknown or non-string plan is refused rather than read as warm.
#[test]
fn cache07_the_summary_plan_round_trips_and_an_unknown_plan_is_refused() -> Result<(), String> {
    let good = serde_json::json!({"session":"ses_cache07_plan", "input":"msg_cache07_plan",
        "compaction":"cache07-plan", "from":1, "source_head":2});
    assert_eq!(Selection::decode(&good.to_string())?.summary_plan, None);
    for plan in SummaryPlan::ALL {
        let mut with = good.clone();
        with["summaryPlan"] = plan.name().into();
        let decoded = Selection::decode(&with.to_string())?;
        assert_eq!(decoded.summary_plan, Some(plan));
        assert_eq!(decoded.encode(), with);
    }
    assert_eq!(
        SummaryPlan::ColdHostedToolOffered.name(),
        "cold:hosted-tool-offered"
    );
    for bad in [
        serde_json::json!("cold:retry"),
        serde_json::json!("hot"),
        serde_json::json!(""),
        serde_json::json!(1),
        serde_json::Value::Null,
    ] {
        let mut with = good.clone();
        with["summaryPlan"] = bad.clone();
        assert!(
            Selection::decode(&with.to_string()).is_err(),
            "accepted summary plan {bad}"
        );
    }
    let mut with_prefix = good.clone();
    with_prefix["preservedPrefixUntil"] = serde_json::json!(1);
    let decoded = Selection::decode(&with_prefix.to_string())?;
    assert_eq!(decoded.preserved_prefix_until, Some(1));
    assert_eq!(decoded.encode(), with_prefix);
    for bad in [
        serde_json::json!(-1),
        serde_json::json!("1"),
        serde_json::Value::Null,
    ] {
        let mut with = good.clone();
        with["preservedPrefixUntil"] = bad.clone();
        assert!(
            Selection::decode(&with.to_string()).is_err(),
            "accepted corrupt preservedPrefixUntil {bad}"
        );
    }
    Ok(())
}

fn capture_test_artifact(
    artifacts: &FilesystemArtifactStore,
    text: &str,
) -> Result<grapt_types::ArtifactRef, Box<dyn std::error::Error>> {
    use grapt_store::artifact::{ArtifactKind, ArtifactStore, CaptureBound, Sensitivity};
    let bound = CaptureBound::new(65_536, 4096).ok_or("bound")?;
    let c = artifacts.capture(
        std::io::Cursor::new(text.as_bytes()),
        bound,
        ArtifactKind::CapturedOutput,
        Sensitivity::SecretBearing,
    )?;
    Ok(c.reference().clone())
}

fn promote_retained_input(
    inbox: &mut Inbox,
    session: &SessionId,
    msg: &MessageId,
    text: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let admitted: EventId = format!("evt_admit_{}", msg.as_str()).parse()?;
    let promoted: EventId = format!("evt_promote_{}", msg.as_str()).parse()?;
    inbox.admit(grapt_session::inbox::AdmitRequest {
        event_id: &admitted,
        session,
        input: msg,
        text,
        delivery: grapt_types::DeliveryMode::Queue,
        resume: true,
        created_ms: 1_788_220_800_001,
    })?;
    inbox
        .promote_next(
            session,
            grapt_session::inbox::PromoteScope::InputAtIdle,
            &mut || promoted.clone(),
            1_788_220_800_002,
        )?
        .ok_or("input was not promoted")?;
    Ok(())
}

fn record_retained_compaction(
    inbox: &mut Inbox,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    epoch: u64,
    cid: &str,
    ev_ref: Option<grapt_types::ArtifactRef>,
    input_msg: &MessageId,
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_store::AggregateId;
    use grapt_types::{
        CompactionDescriptor, CompactionDescriptorParts, ContextEpoch, ContextWindowId,
        NextRequestRef, RetainedHistory, RetentionPolicyVersion, StepNumber,
    };

    let head: i64 = inbox.store().connection().query_row(
        "SELECT COALESCE(MAX(seq), 1) FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1",
        [session.as_str()],
        |row| row.get(0),
    )?;
    let sel = Selection {
        session: session.clone(),
        input: input_msg.clone(),
        compaction: CompactionId::new(cid).ok_or("cid")?,
        from: 1,
        source_head: u64::try_from(head)?,
        preserved_prefix_until: None,
        admission: None,
        server: None,
        summary_plan: None,
    };
    let sel_ref = capture_test_artifact(artifacts, &sel.encode().to_string())?;
    let sum_ref = capture_test_artifact(artifacts, "summary text")?;
    let mut desc = CompactionDescriptor::new(CompactionDescriptorParts {
        id: CompactionId::new(cid).ok_or("cid")?,
        source_session: session.clone(),
        source_epoch: ContextEpoch::new(epoch),
        target_window: ContextWindowId::new(format!("win_{cid}")).ok_or("win")?,
        target_epoch: ContextEpoch::new(epoch + 1),
        trigger: CompactionTrigger::UserRequested,
        retention_policy: RetentionPolicyVersion::new(RETENTION_POLICY).ok_or("pol")?,
        summary: CompactionSummary::ClientReadable { artifact: sum_ref },
        retained: RetainedHistory::DeterministicSelection {
            descriptor: sel_ref.clone(),
        },
        baseline: sel_ref.clone(),
        next_request: NextRequestRef::new(StepNumber::new(1).ok_or("step")?, sel_ref),
    })
    .map_err(|error| format!("{error:?}"))?;
    if let Some(ev) = ev_ref {
        desc = desc.with_verified_evidence(ev);
    }
    let evt: EventId = format!("evt_cmp_{cid}").parse()?;
    let agg = AggregateId::Session(session.clone());
    let held = inbox.store().held_writers();
    let tx = inbox.store_mut().governed_transaction()?;
    grapt_store::compaction::record(
        &tx,
        &evt,
        held.token(&agg)?,
        1_788_220_800_010 + i64::try_from(epoch)?,
        grapt_store::compaction::CompactionAttempt::Settled(&desc),
        &mut [&mut grapt_session::inbox::InboxProjector],
    )?;
    tx.commit()?.discard();
    Ok(())
}

fn open_retained_ev_fixture(
    auth: &grapt_types::DeterministicAuthorities<'_>,
) -> Result<
    (tempfile::TempDir, Inbox, FilesystemArtifactStore, SessionId),
    Box<dyn std::error::Error>,
> {
    use grapt_store::{AggregateId, EventStore};
    use grapt_types::ProjectId;

    let tmp = tempfile::tempdir()?;
    let mut store = EventStore::open_in_memory()?;
    grapt_session::inbox::Inbox::ensure_tables(store.connection())?;
    let artifacts = FilesystemArtifactStore::open(
        tmp.path().join("artifacts"),
        b"retained-ev-test-key".to_vec(),
        Box::new(grapt_store::SystemClock),
    )?;
    let seed = grapt_session::SessionSeed::new(
        ProjectId::new("prj_ret_ev").ok_or("prj")?,
        "/work/ret_ev".to_owned(),
        "ret_ev",
    )?;
    let session = grapt_session::create_session(
        &mut store,
        auth,
        &seed,
        &mut [&mut grapt_session::SessionListProjector],
    )?
    .session;
    store.elect_writer(&AggregateId::Session(session.clone()))?;
    Ok((tmp, Inbox::new(store)?, artifacts, session))
}

#[test]
fn verified_evidence_degrades_on_corrupt_or_missing_and_isolates_across_chain_and_rewind(
) -> Result<(), Box<dyn std::error::Error>> {
    use super::super::tests::{CountingIds, FixedClock};
    use grapt_types::DeterministicAuthorities;
    use std::sync::atomic::AtomicU64;

    let ids = CountingIds(AtomicU64::new(1));
    let auth = DeterministicAuthorities::new(&FixedClock, &ids);
    let (tmp, mut inbox, artifacts, session) = open_retained_ev_fixture(&auth)?;
    let (m1, m2): (MessageId, MessageId) = ("msg_ret_ev_1".parse()?, "msg_ret_ev_2".parse()?);
    promote_retained_input(&mut inbox, &session, &m1, "first prompt")?;

    // 1. Corrupt JSON verified_evidence artifact degrades gracefully to None.
    let corrupt_ref = capture_test_artifact(&artifacts, "{not-valid-evidence-json")?;
    record_retained_compaction(
        &mut inbox,
        &artifacts,
        &session,
        0,
        "c_corrupt",
        Some(corrupt_ref),
        &m1,
    )?;
    assert!(RetainedContext::load(&inbox, &artifacts, &session, &m1)?
        .ok_or("c_corrupt")?
        .verified_evidence
        .is_none());

    // 2. Missing verified_evidence artifact file degrades gracefully to None.
    let missing_ref =
        capture_test_artifact(&artifacts, r#"{"version":1,"rendered":"gone","items":[]}"#)?;
    let obj = tmp
        .path()
        .join("artifacts/objects")
        .join(&missing_ref.id().as_str()[..2])
        .join(missing_ref.id().as_str());
    std::fs::remove_file(obj)?;
    record_retained_compaction(
        &mut inbox,
        &artifacts,
        &session,
        1,
        "c_missing",
        Some(missing_ref),
        &m1,
    )?;
    assert!(RetainedContext::load(&inbox, &artifacts, &session, &m1)?
        .ok_or("c_missing")?
        .verified_evidence
        .is_none());

    // 3. Chained compactions isolate evidence (E2 replaces E1) and rewind hides E2.
    let e1_ref = capture_test_artifact(
        &artifacts,
        r#"{"version":1,"rendered":"EVIDENCE_EPOCH_ONE","items":[]}"#,
    )?;
    record_retained_compaction(
        &mut inbox,
        &artifacts,
        &session,
        2,
        "c_e1",
        Some(e1_ref),
        &m1,
    )?;
    promote_retained_input(&mut inbox, &session, &m2, "second prompt")?;
    let e2_ref = capture_test_artifact(
        &artifacts,
        r#"{"version":1,"rendered":"EVIDENCE_EPOCH_TWO","items":[]}"#,
    )?;
    record_retained_compaction(
        &mut inbox,
        &artifacts,
        &session,
        3,
        "c_e2",
        Some(e2_ref),
        &m2,
    )?;
    let loaded_e2 = RetainedContext::load(&inbox, &artifacts, &session, &m2)?.ok_or("c_e2")?;
    assert_eq!(
        loaded_e2
            .verified_evidence
            .as_ref()
            .map(|e| e.rendered.as_str()),
        Some("EVIDENCE_EPOCH_TWO")
    );
    let selected = grapt_session::rewind::select(inbox.store(), &session, &m2)?;
    grapt_session::rewind::commit(
        inbox.store_mut(),
        &auth,
        &selected,
        &mut [&mut grapt_session::inbox::InboxProjector],
    )?;
    let loaded_after_rewind =
        RetainedContext::load(&inbox, &artifacts, &session, &m1)?.ok_or("c_e1 after rewind")?;
    assert_eq!(
        loaded_after_rewind
            .verified_evidence
            .as_ref()
            .map(|e| e.rendered.as_str()),
        Some("EVIDENCE_EPOCH_ONE")
    );
    Ok(())
}
