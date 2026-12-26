use super::summary_tests::commit_selection_with_policy;
use super::*;
use crate::continuation::retained::{
    RetainedContext, LEGACY_ORIGINAL_USERS_POLICY, RETENTION_POLICY,
};

async fn commit_text(
    owner: &mut impl AttemptOwner,
    attempt: &str,
    text: &str,
) -> Result<(), String> {
    let block = grapt_provider::BlockOrdinal::new(0);
    owner
        .commit(DurableFact::AttemptStarted {
            attempt: PhysicalAttemptId::new(attempt).ok_or("att")?,
        })
        .await
        .map_err(|e| e.to_string())?;
    for fragment in [
        AttemptFragment::TextOpened {
            block,
            state: AdapterState::none(),
        },
        AttemptFragment::TextDelta {
            block,
            text: text.to_owned(),
            state: AdapterState::none(),
        },
        AttemptFragment::TextClosed {
            block,
            state: AdapterState::none(),
        },
    ] {
        owner
            .commit(DurableFact::Fragment {
                fragment: Box::new(fragment),
            })
            .await
            .map_err(|e| e.to_string())?;
    }
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::Stop,
        })
        .await
        .map_err(|e| e.to_string())
}

fn record_unknown_effect(fixture: &Fixture, event_id: &str, call_id: &str) -> Result<(), String> {
    let session = fixture.session.clone();
    let start_evt: EventId = format!("{event_id}_s")
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let evt: EventId = event_id
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let call_id = call_id.to_owned();
    fixture.on_writer(move |inbox| {
        let aggregate = AggregateId::Session(session.clone());
        let writer = inbox
            .store()
            .fencing_token(&aggregate)
            .map_err(|e| e.to_string())?;
        let tx = inbox
            .store_mut()
            .governed_transaction()
            .map_err(|e| e.to_string())?;
        let nested = grapt_store::event::session_tool_nested::encode(
            &grapt_store::event::session_tool_nested::NestedToolStartedFact::new(
                PhysicalAttemptId::new("att_unk").ok_or("att")?,
                ToolCallId::new("call_d2a_read").ok_or("parent")?,
                ToolCallId::new(call_id.clone()).ok_or("call")?,
                grapt_types::ToolDefinitionId::new("shell").ok_or("tool")?,
                grapt_types::ToolSchemaVersion::new("1").ok_or("ver")?,
                grapt_types::ToolTerminalArtifact::new(
                    grapt_types::ArtifactRef::new(
                        grapt_types::ArtifactId::new(format!("art_{call_id}")).ok_or("art")?,
                        2,
                        grapt_types::ArtifactDigest::new("0".repeat(64)).ok_or("dig")?,
                    ),
                    CaptureDisposition::Complete,
                )
                .ok_or("term")?,
            )
            .map_err(|e| e.to_string())?,
        );
        EventStore::append_within(
            &tx,
            grapt_store::AppendInput {
                id: &start_evt,
                aggregate: aggregate.clone(),
                writer,
                kind_name: "session.tool.nested.started",
                version: grapt_types::EventVersion::new(1).ok_or("v1")?,
                created_ms: 1_788_220_800_004,
                data: &nested,
            },
            &mut [],
        )
        .map_err(|e| e.to_string())?;
        EventStore::append_within(
            &tx,
            grapt_store::AppendInput {
                id: &evt,
                aggregate,
                writer,
                kind_name: "session.tool.terminal",
                version: grapt_types::EventVersion::new(1).ok_or("v1")?,
                created_ms: 1_788_220_800_005,
                data: &serde_json::json!({
                    "attempt": "att_unk",
                    "call": call_id,
                    "outcome": {"kind": "failed", "reason": "effect-unknown"},
                }),
            },
            &mut [],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?.discard();
        Ok::<_, String>(())
    })?
}

fn promote_with_delivery(
    fixture: &Fixture,
    id: &str,
    text: &str,
    delivery: DeliveryMode,
) -> Result<MessageId, String> {
    let msg_id: MessageId = id
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let session = fixture.session.clone();
    let text = text.to_owned();
    let id_copy = msg_id.clone();
    let admit: EventId = format!("evt_ad_{id}")
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let prom: EventId = format!("evt_pr_{id}")
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    fixture.on_writer(move |inbox| {
        inbox
            .admit(AdmitRequest {
                event_id: &admit,
                session: &session,
                input: &id_copy,
                text: &text,
                delivery,
                resume: true,
                created_ms: 1_788_220_800_002,
            })
            .map_err(|e| e.to_string())?;
        inbox
            .promote_next(
                &session,
                PromoteScope::InputAtIdle,
                &mut || prom.clone(),
                1_788_220_800_003,
            )
            .map_err(|e| e.to_string())?;
        Ok::<_, String>(())
    })??;
    Ok(msg_id)
}

#[tokio::test]
async fn v4_descriptor_loads_without_preserved_prefix() -> Result<(), String> {
    let v4 = Fixture::new("wp-v4-compat")?;
    v4.record_exchange().await?;
    let cont_v4 = v4.continuation(v4.input.clone())?;
    let cmp_v4 = CompactionId::new("cmp-v4").ok_or("cmp")?;
    let mut prep_v4 = cont_v4.prepare_summary("use the tool", &cmp_v4, 128_000)?;
    prep_v4.selection.preserved_prefix_until = None;
    commit_selection_with_policy(&v4, &prep_v4, cmp_v4, LEGACY_ORIGINAL_USERS_POLICY)?;
    let (art_v4, ses_v4, inp_v4) = (
        Arc::clone(v4.artifacts()?),
        v4.session.clone(),
        v4.input.clone(),
    );
    let loaded_v4 = v4
        .on_writer(move |inbox| {
            RetainedContext::load(inbox, &art_v4, &ses_v4, &inp_v4).map_err(|e| e.to_string())
        })??
        .ok_or("v4 loaded")?;
    assert!(loaded_v4.original_users);
    assert_eq!(loaded_v4.preserved_prefix_until, None);
    Ok(())
}

fn step_down_to_none(
    fixture: &Fixture,
    input: &MessageId,
    mut prepared: crate::continuation::summarization::SummaryPreparation,
) -> Result<crate::continuation::summarization::SummaryPreparation, String> {
    let (art, ses, inp) = (
        Arc::clone(fixture.artifacts()?),
        fixture.session.clone(),
        input.clone(),
    );
    fixture.on_writer(move |inbox| {
        let cfg = crate::continuation::request_context::RequestContextConfig {
            artifacts: &art,
            session: &ses,
            input: &inp,
            redeemer: None,
            compatible_reasoning: Default::default(),
            summary_floor: None,
            background: None,
            retained_users: crate::continuation::retained_users::RetainedBudget::for_window(
                Some(128_000),
                true,
            ),
            active_lens: None,
            lens_diagnostics: None,
        };
        while crate::continuation::summarization::step_down_preserved_prefix(
            &cfg,
            &EngineToolOutputHost,
            inbox,
            &mut prepared,
        )
        .map_err(|e| e.to_string())?
        {}
        Ok::<_, String>(prepared)
    })?
}

#[tokio::test]
async fn v5_warm_prefix_dedups_restarts_and_steps_down() -> Result<(), String> {
    let mut fixture = Fixture::new("wp-v5-dedup")?;
    fixture.record_exchange().await?;
    record_unknown_effect(&fixture, "evt_unk_prefix", "call_unk_in_prefix")?;
    let mut owner = fixture.elect(2, CountingIds(AtomicU64::new(100))).await?;
    commit_text(&mut owner, "att_wp_t1", "Turn 1 complete.").await?;
    drop(owner);

    let _u2 = promote_with_delivery(&fixture, "msg_wp_t2", "TURN_2_START", DeliveryMode::Queue)?;
    let mut owner2 = fixture.elect(3, CountingIds(AtomicU64::new(200))).await?;
    commit_text(
        &mut owner2,
        "att_wp_t2",
        &"Middle work detail. ".repeat(2_000),
    )
    .await?;
    drop(owner2);
    record_unknown_effect(&fixture, "evt_unk_mid", "call_unk_in_middle")?;
    let _u_steer = promote_with_delivery(
        &fixture,
        "msg_wp_steer",
        "STEER_IN_MIDDLE",
        DeliveryMode::Steer,
    )?;
    let mut owner3 = fixture.elect(4, CountingIds(AtomicU64::new(300))).await?;
    commit_text(&mut owner3, "att_wp_t3", "Recent tail turn complete.").await?;
    drop(owner3);
    let u3 = promote_with_delivery(
        &fixture,
        "msg_wp_curr",
        "CURRENT_INPUT",
        DeliveryMode::Queue,
    )?;

    let cont = fixture.continuation(u3.clone())?;
    let pre = cont.request_input("CURRENT_INPUT", false)?;
    let cmp_v5 = CompactionId::new("cmp-v5").ok_or("cmp")?;
    let prepared = cont.prepare_summary("CURRENT_INPUT", &cmp_v5, 128_000)?;
    let prefix_until = prepared.selection.preserved_prefix_until.ok_or_else(|| {
        format!(
            "expected preserved prefix; from={} head={} removed={} retained={} pre={:?}",
            prepared.selection.from,
            prepared.selection.source_head,
            prepared.removed_bytes,
            prepared.retained_bytes,
            pre.len(),
        )
    })?;
    assert!(prefix_until < prepared.selection.from);

    let delta_debug = format!("{:?}", prepared.prefix);
    assert!(
        !delta_debug.contains("use the tool"),
        "objective duplicated: {delta_debug}"
    );
    assert!(
        !delta_debug.contains("call_unk_in_prefix"),
        "prefix unknown duplicated: {delta_debug}"
    );
    assert!(
        delta_debug.contains("STEER_IN_MIDDLE"),
        "middle steer missing: {delta_debug}"
    );
    assert!(
        delta_debug.contains("call_unk_in_middle"),
        "middle unknown missing: {delta_debug}"
    );

    commit_selection_with_policy(&fixture, &prepared, cmp_v5, RETENTION_POLICY)?;
    let post = cont.request_input("CURRENT_INPUT", false)?;
    let preserved_len = prepared.preserved_prefix.len();
    assert!(preserved_len >= 4);
    assert_eq!(post[..preserved_len], pre[..preserved_len]);

    let stepped = step_down_to_none(&fixture, &u3, prepared)?;
    assert_eq!(stepped.selection.preserved_prefix_until, None);
    assert!(stepped.preserved_prefix.is_empty());
    assert_eq!(stepped.removed_bytes, stepped.base_removed_bytes);
    assert!(format!("{:?}", stepped.prefix).contains("use the tool"));

    drop(cont);
    fixture.close();
    let reopened = fixture.reopen(u3)?;
    let restarted = reopened.request_input("CURRENT_INPUT", false)?;
    assert_eq!(
        restarted, post,
        "restart must reconstruct byte-identical context"
    );
    Ok(())
}
