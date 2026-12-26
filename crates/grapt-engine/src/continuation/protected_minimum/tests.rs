use super::*;
use grapt_provider::{CodexToolText, ImageDetail, ImageMedia, InputImage, InputImages};
use grapt_session::inbox::{AdmitRequest, Inbox, PromoteScope, SyntheticAdmitRequest};
use grapt_store::artifact::{ArtifactKind, ArtifactStore, CaptureBound, Sensitivity};
use grapt_store::AggregateId;
use grapt_types::{ClockAuthority, DeliveryMode, EventId, EventVersion, Timestamp};

#[derive(Debug)]
struct TestClock;
impl ClockAuthority for TestClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(1_788_220_800_000)
    }
}

struct TestHost {
    image_dims: Option<(u32, u32)>,
}

impl ToolOutputFormatHost for TestHost {
    fn builtin_tools(&self) -> &'static [&'static str] {
        &[]
    }
    fn decode_permission_ask(
        &self,
        _: &serde_json::Value,
    ) -> Result<
        Option<crate::continuation::tool_outputs::PermissionAskRow>,
        Box<dyn std::error::Error + Send + Sync + 'static>,
    > {
        Ok(None)
    }
    fn replay_image(
        &self,
        _: &str,
    ) -> Result<(CodexToolText, InputImages), Box<dyn std::error::Error + Send + Sync + 'static>>
    {
        let (w, h) = self.image_dims.ok_or("unused")?;
        let img = InputImage::try_new(ImageMedia::Png, "AQID".to_owned(), ImageDetail::High, w, h)
            .map_err(|e| e.to_string())?;
        Ok((
            CodexToolText::try_new(String::new()).map_err(|e| e.to_string())?,
            InputImages::try_new(vec![img]).map_err(|e| e.to_string())?,
        ))
    }
    fn codemode_public_cause(&self, _: grapt_types::ToolFailureReason, _: &str) -> Option<String> {
        None
    }
    fn report_diagnostic(&self, _: String) {}
}

fn promote(
    inbox: &mut Inbox,
    session: &SessionId,
    id: &str,
    text: &str,
    delivery: DeliveryMode,
    synthetic: bool,
) -> Result<(), String> {
    let msg_id: MessageId = id
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let admit: EventId = format!("evt_a_{id}")
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let prom: EventId = format!("evt_p_{id}")
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    if synthetic {
        inbox
            .admit_synthetic(SyntheticAdmitRequest {
                event_id: &admit,
                session,
                input: &msg_id,
                text,
                description: None,
                metadata: None,
                delivery,
                resume: true,
                created_ms: 100,
            })
            .map_err(|e| e.to_string())?;
    } else {
        inbox
            .admit(AdmitRequest {
                event_id: &admit,
                session,
                input: &msg_id,
                text,
                delivery,
                resume: true,
                created_ms: 100,
            })
            .map_err(|e| e.to_string())?;
    }
    inbox
        .promote_next(
            session,
            PromoteScope::InputAtIdle,
            &mut || prom.clone(),
            101,
        )
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn append_event(
    inbox: &mut Inbox,
    session: &SessionId,
    id: &str,
    kind_name: &str,
    version: u16,
    data: &serde_json::Value,
) -> Result<(), String> {
    let writer = inbox
        .store()
        .fencing_token(&AggregateId::Session(session.clone()))
        .map_err(|e| e.to_string())?;
    let evt: EventId = id
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let tx = inbox
        .store_mut()
        .governed_transaction()
        .map_err(|e| e.to_string())?;
    EventStore::append_within(
        &tx,
        grapt_store::AppendInput {
            id: &evt,
            aggregate: AggregateId::Session(session.clone()),
            writer,
            kind_name,
            version: EventVersion::new(u32::from(version)).ok_or("version")?,
            created_ms: 102,
            data,
        },
        &mut [],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?.discard();
    Ok(())
}

fn open_fixture(
    label: &str,
) -> Result<
    (
        std::path::PathBuf,
        FilesystemArtifactStore,
        Inbox,
        SessionId,
    ),
    String,
> {
    let dir = std::env::temp_dir().join(format!("grapt-pm-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let artifacts = FilesystemArtifactStore::open(&dir, b"k".to_vec(), Box::new(TestClock))
        .map_err(|e| e.to_string())?;
    let mut store = EventStore::open_in_memory().map_err(|e| e.to_string())?;
    let session: SessionId = format!("ses_pm_{label}")
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    store
        .elect_writer(&AggregateId::Session(session.clone()))
        .map_err(|e| e.to_string())?;
    let inbox = Inbox::new(store).map_err(|e| e.to_string())?;
    Ok((dir, artifacts, inbox, session))
}

#[test]
fn governing_objective_and_delayed_corrections_survive_20_plus_prompts_in_order(
) -> Result<(), String> {
    let (dir, artifacts, mut inbox, session) = open_fixture("order")?;
    let objective = "GOVERNING OBJECTIVE: migrate parser to zero-copy";
    let steer = "CORRECTION STEER: preserve legacy wire framing";
    let post_cmp = "POST-COMPACTION CORRECTION: keep CLI flags";
    for (id, text, mode, syn) in [
        ("msg_0", objective, DeliveryMode::Queue, false),
        ("msg_syn", "synthetic wake", DeliveryMode::Queue, true),
        ("msg_steer", steer, DeliveryMode::Steer, false),
    ] {
        promote(&mut inbox, &session, id, text, mode, syn)?;
    }
    append_event(
        &mut inbox,
        &session,
        "evt_cmp_1",
        "session.compaction.ended",
        2,
        &serde_json::json!({}),
    )?;
    promote(
        &mut inbox,
        &session,
        "msg_post",
        post_cmp,
        DeliveryMode::Queue,
        false,
    )?;
    for idx in 0..22 {
        let filler = format!("routine-{idx:02}: {}", "f".repeat(1200));
        promote(
            &mut inbox,
            &session,
            &format!("msg_r_{idx}"),
            &filler,
            DeliveryMode::Queue,
            false,
        )?;
    }
    promote(
        &mut inbox,
        &session,
        "msg_curr",
        "current ask",
        DeliveryMode::Queue,
        false,
    )?;

    let current: MessageId = "msg_curr"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let budget = SelectionBudget {
        each: 16_384,
        total_tokens: 4_096,
        units: None,
        history_tool: true,
    };
    let host = TestHost { image_dims: None };
    let selected = select_retained_users(
        &inbox,
        &artifacts,
        &host,
        (&session, &current),
        None,
        EventSeq::new(u64::MAX >> 1),
        budget,
    )
    .map_err(|e| e.to_string())?;
    let texts: Vec<&str> = selected
        .items
        .iter()
        .filter_map(|item| match item {
            CodexInputItem::Message(m) => Some(m.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts.first().copied(), Some(objective));
    let steer_pos = texts.iter().position(|t| *t == steer).ok_or("steer")?;
    let post_pos = texts.iter().position(|t| *t == post_cmp).ok_or("post")?;
    let newest_pos = texts
        .iter()
        .position(|t| t.starts_with("routine-21:"))
        .ok_or("newest")?;
    assert!(0 < steer_pos && steer_pos < post_pos && post_pos < newest_pos);
    assert!(!texts.iter().any(|t| t.contains("synthetic wake")));
    let origin_id: MessageId = "msg_0"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let dedup = select_retained_users(
        &inbox,
        &artifacts,
        &host,
        (&session, &origin_id),
        None,
        EventSeq::new(3),
        budget,
    )
    .map_err(|e| e.to_string())?;
    assert!(dedup.items.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// R2 P1-1: large objective (~8 KiB) + large newest steer (~9 KiB) + small older
/// steer (~1 KiB) -> newest steer is shortened to remaining budget and kept
/// rather than skipped in favor of the older superseded steer.
#[test]
fn large_newest_steer_is_shortened_and_kept_ahead_of_older_steer() -> Result<(), String> {
    let (dir, artifacts, mut inbox, session) = open_fixture("steer_cap")?;
    let objective = format!("OBJ: {}", "o".repeat(8_000));
    let older_steer = format!("OLDER_STEER: {}", "a".repeat(1_000));
    let newest_steer = format!("NEWEST_STEER: {}", "n".repeat(9_000));
    for (id, text, mode) in [
        ("msg_obj", objective.as_str(), DeliveryMode::Queue),
        ("msg_old_s", older_steer.as_str(), DeliveryMode::Steer),
        ("msg_new_s", newest_steer.as_str(), DeliveryMode::Steer),
        ("msg_curr", "current", DeliveryMode::Queue),
    ] {
        promote(&mut inbox, &session, id, text, mode, false)?;
    }
    let current: MessageId = "msg_curr"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let budget = SelectionBudget {
        each: 16_384,
        total_tokens: 4_096,
        units: None,
        history_tool: true,
    };
    let selected = select_retained_users(
        &inbox,
        &artifacts,
        &TestHost { image_dims: None },
        (&session, &current),
        None,
        EventSeq::new(u64::MAX >> 1),
        budget,
    )
    .map_err(|e| e.to_string())?;
    let texts: Vec<&str> = selected
        .items
        .iter()
        .filter_map(|item| match item {
            CodexInputItem::Message(m) => Some(m.content.as_str()),
            _ => None,
        })
        .collect();
    assert!(texts.first().is_some_and(|t| t.starts_with("OBJ: ")));
    assert!(
        texts.iter().any(|t| t.starts_with("NEWEST_STEER: ")),
        "newest steer must be shortened and kept: {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.starts_with("OLDER_STEER: ")),
        "older superseded steer must not displace newest steer: {texts:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// R2 P1-2: an ImageUser governing objective whose attached image alone exceeds
/// the 4,096-token budget keeps its bounded text with an image-omitted notice.
#[test]
fn high_token_image_governing_objective_keeps_bounded_text() -> Result<(), String> {
    let (dir, artifacts, mut inbox, session) = open_fixture("image_obj")?;
    let bound = CaptureBound::new(4_096, 4_096).ok_or("bound")?;
    let receipt = artifacts
        .capture(
            std::io::Cursor::new(b"{}"),
            bound,
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        )
        .map_err(|e| e.to_string())?;
    let reference = receipt.reference();
    let msg_id: MessageId = "msg_img_obj"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let admit: EventId = "evt_img_a"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let prom: EventId = "evt_img_p"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let meta_refs = [reference.clone()];
    inbox
        .admit_with_images(
            AdmitRequest {
                event_id: &admit,
                session: &session,
                input: &msg_id,
                text: "GOVERNING IMAGE OBJECTIVE: fix screenshot layout",
                delivery: DeliveryMode::Queue,
                resume: true,
                created_ms: 100,
            },
            &meta_refs,
        )
        .map_err(|e| e.to_string())?;
    inbox
        .promote_next(
            &session,
            PromoteScope::InputAtIdle,
            &mut || prom.clone(),
            101,
        )
        .map_err(|e| e.to_string())?;
    promote(
        &mut inbox,
        &session,
        "msg_curr",
        "follow up",
        DeliveryMode::Queue,
        false,
    )?;
    let current: MessageId = "msg_curr"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    // 1920x1080 image -> > 4,096 estimated tokens.
    let host = TestHost {
        image_dims: Some((1920, 1080)),
    };
    let budget = SelectionBudget {
        each: 16_384,
        total_tokens: 4_096,
        units: None,
        history_tool: true,
    };
    let selected = select_retained_users(
        &inbox,
        &artifacts,
        &host,
        (&session, &current),
        None,
        EventSeq::new(u64::MAX >> 1),
        budget,
    )
    .map_err(|e| e.to_string())?;
    let Some(CodexInputItem::Message(msg)) = selected.items.first() else {
        return Err(format!("expected text fallback, got {:?}", selected.items));
    };
    assert!(msg
        .content
        .starts_with("GOVERNING IMAGE OBJECTIVE: fix screenshot layout"));
    assert!(msg.content.contains("Attached images omitted to fit"));
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn consolidated_uncertainty_notice_bounds_many_unknown_effects_to_one_item() -> Result<(), String> {
    let mut store = EventStore::open_in_memory().map_err(|e| e.to_string())?;
    let session: SessionId = "ses_pm_unc"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    store
        .elect_writer(&AggregateId::Session(session.clone()))
        .map_err(|e| e.to_string())?;
    assert!(
        consolidated_uncertainty_notice(&store, &session, None, EventSeq::new(100))
            .map_err(|e| e.to_string())?
            .is_none()
    );
    let writer = store
        .fencing_token(&AggregateId::Session(session.clone()))
        .map_err(|e| e.to_string())?;
    let tx = store.governed_transaction().map_err(|e| e.to_string())?;
    for idx in 0..12 {
        let evt: EventId = format!("evt_u_{idx}")
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        let data = serde_json::json!({
            "attempt": "att_1",
            "call": format!("call_unknown_{idx:02}"),
            "outcome": {"kind": "failed", "reason": "effect-unknown"}
        });
        EventStore::append_within(
            &tx,
            grapt_store::AppendInput {
                id: &evt,
                aggregate: AggregateId::Session(session.clone()),
                writer,
                kind_name: "session.tool.terminal",
                version: EventVersion::new(1).ok_or("v1")?,
                created_ms: 100 + idx,
                data: &data,
            },
            &mut [],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?.discard();
    let notice = consolidated_uncertainty_notice(&store, &session, None, EventSeq::new(100))
        .map_err(|e| e.to_string())?
        .ok_or("expected consolidated notice")?;
    let CodexInputItem::Message(msg) = notice else {
        return Err("expected user message".into());
    };
    assert!(msg.content.starts_with(UNCERTAINTY_NOTICE_HEADER));
    assert!(msg.content.len() <= MAX_UNCERTAINTY_NOTICE_BYTES);
    assert!(msg.content.contains(EARLIER_UNKNOWN_MARKER));
    assert!(msg.content.contains("call_unknown_11"));
    Ok(())
}

#[test]
fn consolidated_uncertainty_notice_keeps_newest_past_sixteen_without_prior_compaction(
) -> Result<(), String> {
    let mut store = EventStore::open_in_memory().map_err(|e| e.to_string())?;
    let session: SessionId = "ses_pm_unc_20"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    store
        .elect_writer(&AggregateId::Session(session.clone()))
        .map_err(|e| e.to_string())?;
    let writer = store
        .fencing_token(&AggregateId::Session(session.clone()))
        .map_err(|e| e.to_string())?;
    let tx = store.governed_transaction().map_err(|e| e.to_string())?;
    for idx in 1..=20 {
        let evt: EventId = format!("evt_u20_{idx}")
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        let data = serde_json::json!({
            "attempt": "att_1",
            "call": format!("call_unknown_{idx:02}"),
            "outcome": {"kind": "failed", "reason": "effect-unknown"}
        });
        EventStore::append_within(
            &tx,
            grapt_store::AppendInput {
                id: &evt,
                aggregate: AggregateId::Session(session.clone()),
                writer,
                kind_name: "session.tool.terminal",
                version: EventVersion::new(1).ok_or("v1")?,
                created_ms: 100 + idx,
                data: &data,
            },
            &mut [],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?.discard();
    let notice = consolidated_uncertainty_notice(&store, &session, None, EventSeq::new(100))
        .map_err(|e| e.to_string())?
        .ok_or("expected consolidated notice")?;
    let CodexInputItem::Message(msg) = notice else {
        return Err("expected user message".into());
    };
    assert!(msg.content.starts_with(UNCERTAINTY_NOTICE_HEADER));
    assert!(msg.content.len() <= MAX_UNCERTAINTY_NOTICE_BYTES);
    assert!(msg.content.contains("call_unknown_20"));
    assert!(msg.content.contains(EARLIER_UNKNOWN_MARKER));
    Ok(())
}

#[test]
fn oversized_text_and_image_governing_objective_does_not_double_shorten() -> Result<(), String> {
    let (dir, artifacts, mut inbox, session) = open_fixture("image_big")?;
    let bound = CaptureBound::new(4_096, 4_096).ok_or("bound")?;
    let receipt = artifacts
        .capture(
            std::io::Cursor::new(b"{}"),
            bound,
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        )
        .map_err(|e| e.to_string())?;
    let msg_id: MessageId = "msg_img_big"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let admit: EventId = "evt_img_big_a"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let prom: EventId = "evt_img_big_p"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let big_text = format!("GOVERNING IMAGE TEXT: {}", "detail ".repeat(1_600));
    inbox
        .admit_with_images(
            AdmitRequest {
                event_id: &admit,
                session: &session,
                input: &msg_id,
                text: &big_text,
                delivery: DeliveryMode::Queue,
                resume: true,
                created_ms: 100,
            },
            &[receipt.reference().clone()],
        )
        .map_err(|e| e.to_string())?;
    inbox
        .promote_next(
            &session,
            PromoteScope::InputAtIdle,
            &mut || prom.clone(),
            101,
        )
        .map_err(|e| e.to_string())?;
    promote(
        &mut inbox,
        &session,
        "msg_img_big_mid",
        "middle turn",
        DeliveryMode::Queue,
        false,
    )?;
    promote(
        &mut inbox,
        &session,
        "msg_img_big_curr",
        "follow up",
        DeliveryMode::Queue,
        false,
    )?;
    let current: MessageId = "msg_img_big_curr"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let host = TestHost {
        image_dims: Some((1920, 1080)),
    };
    let budget = SelectionBudget {
        each: 16_384,
        total_tokens: 4_096,
        units: None,
        history_tool: true,
    };
    let mut selected = select_retained_users(
        &inbox,
        &artifacts,
        &host,
        (&session, &current),
        None,
        EventSeq::new(u64::MAX >> 1),
        budget,
    )
    .map_err(|e| e.to_string())?;
    super::super::retained_users::withdraw_history_tool(
        &mut selected.items,
        &selected.shortened,
        &BTreeSet::new(),
        &BTreeSet::new(),
    );
    let Some(CodexInputItem::Message(msg)) = selected.items.first() else {
        return Err(format!("expected text fallback, got {:?}", selected.items));
    };
    assert!(msg.content.starts_with("GOVERNING IMAGE TEXT: "));
    assert!(msg.content.ends_with(IMAGE_OMITTED_NOTE));
    assert!(!msg.content.contains(SHORTENED_NOTE));
    assert!(!msg.content.contains("read_history"));
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn tiny_window_long_message_id_preserves_governing_objective_opening() -> Result<(), String> {
    let long_id: MessageId = format!("msg_{}", "a".repeat(60))
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let mut message = PromotedMessage {
        input: long_id,
        kind: grapt_session::inbox::PromotedInputKind::User,
        text: format!("GOVERNING OBJECTIVE: {}", "keep opening text ".repeat(40)),
        description: None,
        metadata: None,
        seq: 1,
    };
    let budget = SelectionBudget {
        each: MIN_OBJECTIVE_UNITS,
        total_tokens: MIN_OBJECTIVE_UNITS / 4,
        units: Some(MIN_OBJECTIVE_UNITS),
        history_tool: true,
    };
    assert_eq!(
        bound_retained_for(&mut message, budget, RetentionPriority::GoverningObjective),
        Some(true)
    );
    assert!(
        message.text.starts_with("GOVERNING OBJECTIVE: "),
        "opening objective text lost: {:?}",
        message.text
    );
    let item = CodexInputItem::Message(InputMessage {
        role: MessageRole::User,
        content: message.text,
    });
    let charged = charge(&item).ok_or("charge")?;
    assert!(
        charged <= MIN_OBJECTIVE_UNITS,
        "charged {charged} > {MIN_OBJECTIVE_UNITS}"
    );
    Ok(())
}

#[test]
fn correction_plan_has_no_correlated_lookup() -> Result<(), Box<dyn std::error::Error>> {
    let inbox = Inbox::new(EventStore::open_in_memory()?)?;
    let sql = correction_sql(&HistoryVisibility::default());
    let mut explain = inbox
        .store()
        .connection()
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let plan = explain
        .query_map(("ses_plan", "msg_current", 100, 10, 32), |row| {
            row.get::<_, String>(3)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    assert!(
        !plan.iter().any(|line| line.contains("CORRELATED")),
        "{plan:?}"
    );
    Ok(())
}

#[test]
fn corrections_respect_fractional_boundaries_rewinds_and_limits(
) -> Result<(), Box<dyn std::error::Error>> {
    let conn = rusqlite::Connection::open_in_memory()?;
    let session: SessionId = "ses_cuts".parse()?;
    let current: MessageId = "msg_current".parse()?;
    // SQLite's INTEGER affinity still accepts REALs in these non-STRICT tables.
    conn.execute_batch(r#"
        CREATE TABLE event (aggregate_family TEXT, aggregate_id TEXT, seq INTEGER, type TEXT, data TEXT);
        CREATE INDEX event_aggregate_type_seq_idx ON event (aggregate_family, aggregate_id, type, seq);
        CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, delivery TEXT, seq INTEGER);
        INSERT INTO event VALUES
          ('session','ses_cuts',2.5,'session.execution.started.1','{}'),
          ('session','ses_cuts',4,'session.input.promoted.1','{"sessionID":"ses_cuts","inputID":"msg_cut"}'),
          ('session','ses_cuts',5,'session.execution.failed.1','{}'),
          ('session','ses_cuts',6.5,'session.compaction.ended.1','{}'),
          ('session','ses_cuts',7,'session.revert.committed.1','{"sessionID":"ses_cuts","to":"msg_cut"}'),
          ('session','ses_cuts',9.5,'session.compaction.ended.2','{}'),
          ('session','ses_cuts',10,'session.compaction.ended.1','{}');
        INSERT INTO session_message VALUES
          ('msg_a','ses_cuts','user','steer',3), ('msg_cut','ses_cuts','user','steer',4),
          ('msg_b','ses_cuts','user','steer',8), ('msg_c','ses_cuts','user','steer',9);
    "#)?;
    let visibility = HistoryVisibility::read(&conn, &session)?;
    let read = |until| {
        correction_sequences(
            &conn,
            &session,
            &current,
            EventSeq::new(until),
            &visibility,
            None,
        )
    };
    assert_eq!(read(4)?, [EventSeq::new(3)]);
    assert_eq!(read(9)?, [EventSeq::new(8), EventSeq::new(3)]);
    // The visible fractional anchor must fail even without a following user.
    assert!(matches!(
        read(10),
        Err(ProtectedMinimumError::Sqlite(
            rusqlite::Error::InvalidColumnType(0, _, rusqlite::types::Type::Real)
        ))
    ));
    let mut statement = conn.prepare(&correction_sql(&visibility))?;
    let rows = statement
        .query_map((session.as_str(), current.as_str(), 11, 1, 1), |row| {
            row.get::<_, i64>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(rows, [9]);
    Ok(())
}
