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

pub(super) fn promote_with_delivery(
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

fn request_with_overlays(
    fixture: &Fixture,
    input: &MessageId,
    prompt: &str,
) -> Result<Vec<CodexInputItem>, String> {
    let (art, ses, inp, prompt) = (
        Arc::clone(fixture.artifacts()?),
        fixture.session.clone(),
        input.clone(),
        prompt.to_owned(),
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
        crate::continuation::request_context::request_with_instructions(
            &cfg,
            &EngineToolOutputHost,
            inbox,
            &prompt,
            false,
            &[],
        )
        .map(|(items, _, _)| items)
        .map_err(|e| e.to_string())
    })?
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
    let pre = request_with_overlays(&fixture, &u3, "CURRENT_INPUT")?;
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
    let post = request_with_overlays(&fixture, &u3, "CURRENT_INPUT")?;
    let preserved_len = prepared.preserved_prefix.len();
    assert!(preserved_len >= 4);
    assert_eq!(post[..preserved_len], pre[..preserved_len]);
    let post_assembled = cont.request_input("CURRENT_INPUT", false)?;

    let mut stepped = step_down_to_none(&fixture, &u3, prepared)?;
    assert_eq!(stepped.selection.preserved_prefix_until, None);
    assert!(stepped.preserved_prefix.is_empty());
    assert_eq!(stepped.removed_bytes, stepped.base_removed_bytes);
    assert!(format!("{:?}", stepped.prefix).contains("use the tool"));
    assert!(format!("{:?}", stepped.protected_minimum).contains("use the tool"));
    let ledger = crate::continuation::retained_users::LEDGER_LABEL;
    let has_ledger = |items: &[CodexInputItem]| {
        items
            .iter()
            .any(|item| matches!(item, CodexInputItem::Message(m) if m.content.starts_with(ledger)))
    };
    assert!(has_ledger(&stepped.prefix));
    stepped.drop_tool_ledger();
    assert!(!has_ledger(&stepped.prefix));
    assert!(format!("{:?}", stepped.prefix).contains("use the tool"));

    drop(cont);
    fixture.close();
    let reopened = fixture.reopen(u3)?;
    let restarted = reopened.request_input("CURRENT_INPUT", false)?;
    assert_eq!(
        restarted, post_assembled,
        "restart must reconstruct byte-identical context"
    );
    Ok(())
}

pub(super) fn target_for(
    family: grapt_provider::ProtocolFamily,
    model: &str,
) -> Result<grapt_provider::CompactionTarget, String> {
    target_on(family, model, "acc")
}

pub(super) fn target_on(
    family: grapt_provider::ProtocolFamily,
    model: &str,
    account: &str,
) -> Result<grapt_provider::CompactionTarget, String> {
    let provider_name = if family.is_anthropic() {
        "anthropic"
    } else {
        "openai"
    };
    let provider = grapt_types::ProviderId::new(provider_name).ok_or("prov")?;
    let model_id = grapt_types::ModelId::new(model).ok_or("model")?;
    let record = grapt_types::ModelCatalogRecord::new(
        provider.clone(),
        model_id.clone(),
        grapt_types::BaseModelId::new(model).ok_or("base")?,
        grapt_types::ModelFamilyId::new(provider_name).ok_or("fam")?,
        None,
    );
    let catalog = grapt_types::ModelCatalog::load(
        grapt_types::ModelCatalogVersion::new("v1").ok_or("ver")?,
        vec![record],
    )
    .ok_or("catalog")?;
    let resolved = grapt_types::ModelRegistry::install(catalog)
        .issue(
            &provider,
            &model_id,
            None,
            grapt_types::RoutingRequest {
                route: grapt_types::ModelRouteId::new("route").ok_or("route")?,
                account: grapt_types::AccountId::new(account).ok_or("acc")?,
                credential_version: grapt_types::CredentialVersion::new("cred").ok_or("cred")?,
                policy: grapt_types::PolicyVersion::new("pol").ok_or("pol")?,
            },
        )
        .map_err(|e| format!("issue: {e:?}"))?;
    Ok(grapt_provider::CompactionTarget::of(&resolved, family))
}

fn record_instruction_update(fixture: &Fixture) -> Result<(), String> {
    let ses = fixture.session.clone();
    fixture.on_writer(move |inbox| {
        let store = inbox.store_mut();
        let key = grapt_types::InstructionKey::new("project/AGENTS.md").ok_or("key")?;
        for (idx, text) in [(1, "v1"), (2, "v2")] {
            let event: EventId = format!("evt_inst_{idx}").parse().map_err(|_| "event")?;
            grapt_session::instruction::InstructionService::refresh(
                store,
                grapt_session::instruction::RefreshInput {
                    event,
                    session: ses.clone(),
                    created_ms: 1_788_220_800_009 + idx,
                    required: vec![key.clone()],
                    observations: vec![grapt_session::instruction::SourceObservation::Available {
                        key: key.clone(),
                        value: grapt_session::instruction::InstructionValue::Text(text.to_owned()),
                    }],
                },
            )
            .map_err(|e| e.to_string())?;
        }
        Ok::<_, String>(())
    })?
}

#[tokio::test]
async fn chained_compaction_response_groups_route_switch_and_instruction_guard(
) -> Result<(), String> {
    // 1. ToolOutput-ending preserved prefix + Assistant-leading delta passes
    //    response_groups::validate, and chained compaction avoids double-subtraction.
    let fixture = Fixture::new("wp-chained-rg")?;
    fixture.record_exchange().await?;
    let mut owner2 = fixture.elect(2, CountingIds(AtomicU64::new(100))).await?;
    commit_text(&mut owner2, "att_c1", &"Large middle one. ".repeat(1_800)).await?;
    drop(owner2);
    let u2 = promote_with_delivery(&fixture, "msg_c_u2", "TURN_2", DeliveryMode::Queue)?;
    let cont1 = fixture.continuation(u2.clone())?;
    let cmp1 = CompactionId::new("cmp-chain-1").ok_or("cmp1")?;
    let prep1 = cont1.prepare_summary("TURN_2", &cmp1, 128_000)?;
    let u1 = prep1
        .selection
        .preserved_prefix_until
        .ok_or("expected prefix on compaction 1")?;
    assert!(prep1.removed_bytes > 2_048);
    commit_selection_with_policy(&fixture, &prep1, cmp1, RETENTION_POLICY)?;
    let post1 = cont1.request_input("TURN_2", false)?;
    grapt_provider::validate_response_groups(&post1).map_err(|e| e.to_owned())?;

    // Cross-provider route switch re-validates on AnthropicMessages cleanly.
    let anthropic = target_for(
        grapt_provider::ProtocolFamily::AnthropicMessages,
        "claude-sonnet-4-5",
    )?;
    let (art, ses, inp) = (
        Arc::clone(fixture.artifacts()?),
        fixture.session.clone(),
        u2.clone(),
    );
    let switched = fixture.on_writer(move |inbox| {
        let cfg = crate::continuation::request_context::RequestContextConfig {
            artifacts: &art,
            session: &ses,
            input: &inp,
            redeemer: Some(&anthropic),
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
        crate::continuation::request_context::request_with_instructions(
            &cfg,
            &EngineToolOutputHost,
            inbox,
            "TURN_2",
            false,
            &[],
        )
        .map_err(|e| e.to_string())
    })??;
    grapt_provider::validate_response_groups(&switched.0).map_err(|e| e.to_owned())?;

    // Second compaction (chained): base_removed_bytes includes preserved prefix + summary1 + middle2.
    let mut owner3 = fixture.elect(3, CountingIds(AtomicU64::new(200))).await?;
    commit_text(&mut owner3, "att_c2", &"Large middle two. ".repeat(1_800)).await?;
    drop(owner3);
    let u3 = promote_with_delivery(&fixture, "msg_c_u3", "TURN_3", DeliveryMode::Queue)?;
    let cont2 = fixture.continuation(u3.clone())?;
    let cmp2 = CompactionId::new("cmp-chain-2").ok_or("cmp2")?;
    let prep2 = cont2.prepare_summary("TURN_3", &cmp2, 128_000)?;
    let p2 = prep2
        .selection
        .preserved_prefix_until
        .ok_or("expected chained prefix")?;
    assert!(
        p2 <= u1 && prep2.base_removed_bytes > prep2.removed_bytes && prep2.removed_bytes > 2_048
    );

    // 2. Active instruction update disables warm-prefix preservation so
    //    InstructionProjector never mutates `system` behind a preserved prefix.
    record_instruction_update(&fixture)?;
    let cmp3 = CompactionId::new("cmp-chain-3").ok_or("cmp3")?;
    let prep3 = cont2.prepare_summary("TURN_3", &cmp3, 128_000)?;
    assert_eq!(prep3.selection.preserved_prefix_until, None);
    Ok(())
}

fn record_instruction_baseline(
    fixture: &Fixture,
    event_id: &str,
    text: &str,
    layered: bool,
) -> Result<(), String> {
    use grapt_session::instruction::{
        InstructionValue, SourceObservation, LAYERED_PREFIX, PREFIX_LAYOUT_KEY,
    };
    let ses = fixture.session.clone();
    let evt: EventId = event_id.parse().map_err(|_| "event")?;
    let text = text.to_owned();
    fixture.on_writer(move |inbox| {
        let store = inbox.store_mut();
        let key = grapt_types::InstructionKey::new("project/AGENTS.md").ok_or("key")?;
        let mut baseline = vec![SourceObservation::Available {
            key: key.clone(),
            value: InstructionValue::Text(text),
        }];
        if layered {
            baseline.push(SourceObservation::AvailableAtEpochStart {
                key: grapt_types::InstructionKey::new(PREFIX_LAYOUT_KEY).ok_or("layout key")?,
                value: InstructionValue::Text(LAYERED_PREFIX.to_owned()),
            });
        }
        grapt_session::instruction::InstructionService::refresh(
            store,
            grapt_session::instruction::RefreshInput {
                event: evt,
                session: ses,
                created_ms: 1_788_220_800_020,
                required: vec![key.clone()],
                observations: baseline,
            },
        )
        .map_err(|e| e.to_string())?;
        Ok::<_, String>(())
    })?
}

fn record_rewind(
    fixture: &Fixture,
    event_id: &str,
    to: &MessageId,
    with_projector: bool,
) -> Result<(), String> {
    let session = fixture.session.clone();
    let evt: EventId = event_id.parse().map_err(|_| "evt")?;
    let to = to.as_str().to_owned();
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
        let mut instructions = grapt_session::instruction::InstructionProjector;
        let mut projectors: Vec<&mut dyn grapt_store::Projector> = if with_projector {
            vec![&mut instructions]
        } else {
            Vec::new()
        };
        EventStore::append_within(
            &tx,
            grapt_store::AppendInput {
                id: &evt,
                aggregate,
                writer,
                kind_name: "session.revert.committed",
                version: grapt_types::EventVersion::new(1).ok_or("v1")?,
                created_ms: 1_788_220_800_025,
                data: &serde_json::json!({"sessionID": session.as_str(), "to": to}),
            },
            &mut projectors,
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?.discard();
        Ok::<_, String>(())
    })?
}

fn request_recovery(
    fixture: &Fixture,
    input: &MessageId,
    prompt: &str,
) -> Result<
    (
        Vec<CodexInputItem>,
        crate::continuation::request_context::PlannedHistoryIndices,
    ),
    String,
> {
    let (art, ses, inp, prompt) = (
        Arc::clone(fixture.artifacts()?),
        fixture.session.clone(),
        input.clone(),
        prompt.to_owned(),
    );
    let (items, _, _, indices, _) = fixture.on_writer(move |inbox| {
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
        crate::continuation::request_context::request_with_instructions_recovery(
            &cfg,
            &EngineToolOutputHost,
            inbox,
            &prompt,
            false,
            &[],
        )
        .map_err(|e| e.to_string())
    })??;
    Ok((items, indices))
}

/// The epoch after a baseline without the layout rearranges it, so a prefix
/// kept verbatim behind it would follow instructions it was never sent with.
#[tokio::test]
async fn a_baseline_recorded_before_the_layout_keeps_no_warm_prefix() -> Result<(), String> {
    for layered in [true, false] {
        let fixture = Fixture::new("wp-layout")?;
        record_instruction_baseline(&fixture, "evt_inst_layout", "v1", layered)?;
        fixture.record_exchange().await?;
        let mut owner = fixture.elect(2, CountingIds(AtomicU64::new(300))).await?;
        commit_text(&mut owner, "att_layout", &"Middle work. ".repeat(1_800)).await?;
        drop(owner);
        let user = promote_with_delivery(&fixture, "msg_layout", "CURRENT", DeliveryMode::Queue)?;
        let compaction = CompactionId::new("cmp-layout").ok_or("cmp")?;
        let summary =
            (fixture.continuation(user)?).prepare_summary("CURRENT", &compaction, 128_000)?;
        assert_eq!(summary.selection.preserved_prefix_until.is_some(), layered);
    }
    Ok(())
}

/// A Grapt without the layout committed a warm prefix, and this one opened the
/// Session before anything else was sent. The epoch it begins there rearranges
/// the instructions that prefix, signed thinking included, was produced under.
#[tokio::test]
async fn a_warm_prefix_ends_when_the_upgrade_after_it_rearranges_the_instructions(
) -> Result<(), String> {
    for (promoted, kept) in [(true, true), (false, false)] {
        let fixture = Fixture::new("wp-upgrade")?;
        fixture.record_exchange().await?;
        let mut owner = fixture.elect(2, CountingIds(AtomicU64::new(300))).await?;
        commit_text(&mut owner, "att_upgrade", &"Middle work. ".repeat(1_800)).await?;
        drop(owner);
        let user = promote_with_delivery(&fixture, "msg_upgrade", "NOW", DeliveryMode::Queue)?;
        let compaction = CompactionId::new("cmp-upgrade").ok_or("cmp")?;
        // Selected before any baseline is held, as a Grapt that did not ask
        // for the layout selected it.
        let summary =
            (fixture.continuation(user.clone())?).prepare_summary("NOW", &compaction, 128_000)?;
        let items = summary.preserved_prefix.len();
        assert!(items > 0 && summary.selection.preserved_prefix_until.is_some());
        record_instruction_baseline(&fixture, "evt_inst_before", "v1", promoted)?;
        commit_selection_with_policy(&fixture, &summary, compaction, RETENTION_POLICY)?;
        // Until the layout is recorded, the prefix still follows its baseline.
        let (_, indices) = request_recovery(&fixture, &user, "NOW")?;
        assert_eq!(indices.preserved_prefix_items, items);
        record_instruction_baseline(&fixture, "evt_inst_after", "v1", true)?;
        for _ in 0..2 {
            let (input, indices) = request_recovery(&fixture, &user, "NOW")?;
            assert_eq!(indices.preserved_prefix_items, if kept { items } else { 0 });
            assert_eq!(input.starts_with(&summary.preserved_prefix), kept);
        }
    }
    Ok(())
}

#[tokio::test]
async fn over_16_unknown_effects_and_rewind_keep_prefix_byte_identical() -> Result<(), String> {
    let fixture = Fixture::new("wp-over16-unk")?;
    // Pre-compaction rewind writes a fresh full instruction baseline; warm prefix
    // must STILL activate after a pre-compaction rewind with no later updates.
    record_instruction_baseline(&fixture, "evt_inst_pre_rev", "v1", true)?;
    fixture.record_exchange().await?;
    let rewound_u = promote_with_delivery(&fixture, "msg_rewound", "DROP_ME", DeliveryMode::Queue)?;
    record_unknown_effect(&fixture, "evt_unk_rewound", "call_unk_rewound")?;
    record_rewind(&fixture, "evt_rev_pre", &rewound_u, true)?;
    record_instruction_baseline(&fixture, "evt_inst_post_rev", "v1", true)?;

    for idx in 0..18 {
        record_unknown_effect(
            &fixture,
            &format!("evt_unk_{idx:02}"),
            &format!("call_unk_{idx:02}"),
        )?;
    }
    let mut owner2 = fixture.elect(2, CountingIds(AtomicU64::new(300))).await?;
    commit_text(&mut owner2, "att_u2", &"Middle work. ".repeat(1_800)).await?;
    drop(owner2);
    let u2 = promote_with_delivery(&fixture, "msg_u16_cur", "CURRENT", DeliveryMode::Queue)?;
    let cont = fixture.continuation(u2.clone())?;
    let pre = request_with_overlays(&fixture, &u2, "CURRENT")?;
    let cmp = CompactionId::new("cmp-u16").ok_or("cmp")?;
    let prep = cont.prepare_summary("CURRENT", &cmp, 128_000)?;
    let until = prep
        .selection
        .preserved_prefix_until
        .ok_or("expected preserved prefix with >16 unknown effects after pre-compaction rewind")?;
    commit_selection_with_policy(&fixture, &prep, cmp, RETENTION_POLICY)?;
    let post = request_with_overlays(&fixture, &u2, "CURRENT")?;
    let n = prep.preserved_prefix.len();
    assert!(n >= 20 && until < prep.selection.from);
    assert_eq!(post[..n], pre[..n]);
    let prefix_dbg = format!("{:?}", &post[..n]);
    assert!(prefix_dbg.contains("call_unk_00") && prefix_dbg.contains("call_unk_15"));
    assert!(prefix_dbg.contains("Additional unknown effects occurred after the 16 listed above"));
    assert!(!prefix_dbg.contains("call_unk_rewound"));

    // Post-compaction rewind resets instructions after rewritten_at -> disables warm prefix.
    let later = promote_with_delivery(&fixture, "msg_u16_later", "LATER", DeliveryMode::Queue)?;
    record_rewind(&fixture, "evt_rev_post", &later, false)?;
    let (_, post_rewind_indices) = request_recovery(&fixture, &u2, "CURRENT")?;
    assert_eq!(
        post_rewind_indices.preserved_prefix_items, 0,
        "post-compaction rewind must disable warm prefix"
    );
    Ok(())
}

#[tokio::test]
async fn nested_unknown_effect_between_call_and_output_keeps_tool_group_intact(
) -> Result<(), String> {
    check_nested_unknown_effect(false).await?;
    check_nested_unknown_effect(true).await
}

async fn check_nested_unknown_effect(parent_unknown: bool) -> Result<(), String> {
    let fixture = Fixture::new("wp-nested-mid")?;
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &fixture.input,
        "use the tool",
    )?;
    let mut owner = fixture.elect(1, CountingIds::default()).await?;
    let attempt = PhysicalAttemptId::new("pat_nested_mid").ok_or("att")?;
    let call = ToolCallId::new("call_d2a_read").ok_or("call")?;
    owner
        .commit(DurableFact::AttemptStarted { attempt })
        .await
        .map_err(|e| e.reason)?;
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call: call.clone(),
                tool: READ_TOOL.to_owned(),
                input: r#"{"path":"fixture.txt"}"#.to_owned(),
                execution: ToolExecution::Local,
                state: AdapterState::none(),
            }),
        })
        .await
        .map_err(|e| e.reason)?;
    // Commit nested unknown effect strictly between parent ToolCalled and ToolTerminal.
    record_unknown_effect(&fixture, "evt_nested_between", "call_nested_between")?;
    let outcome = if parent_unknown {
        ToolTerminalOutcome::Failed {
            reason: grapt_types::ToolFailureReason::EffectUnknown,
            detail: None,
        }
    } else {
        ToolTerminalOutcome::Completed {
            output: Some(fixture.capture_output(b"parent output")?.1),
        }
    };
    owner
        .commit(DurableFact::ToolTerminal { call, outcome })
        .await
        .map_err(|e| e.reason)?;
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::ToolCalls,
        })
        .await
        .map_err(|e| e.reason)?;
    drop(owner);

    let mut owner2 = fixture.elect(2, CountingIds(AtomicU64::new(400))).await?;
    commit_text(&mut owner2, "att_nm2", &"Middle bulk. ".repeat(1_800)).await?;
    drop(owner2);
    let u2 = promote_with_delivery(&fixture, "msg_nm_cur", "NOW", DeliveryMode::Queue)?;
    let cont = fixture.continuation(u2.clone())?;
    let pre = request_with_overlays(&fixture, &u2, "NOW")?;
    grapt_provider::validate_response_groups(&pre).map_err(|e| e.to_owned())?;
    let cmp = CompactionId::new("cmp-nm").ok_or("cmp")?;
    let prep = cont.prepare_summary("NOW", &cmp, 128_000)?;
    assert!(prep.selection.preserved_prefix_until.is_some());
    grapt_provider::validate_response_groups(&prep.preserved_prefix).map_err(|e| e.to_owned())?;
    commit_selection_with_policy(&fixture, &prep, cmp, RETENTION_POLICY)?;
    let (post, indices) = request_recovery(&fixture, &u2, "NOW")?;
    grapt_provider::validate_response_groups(&post).map_err(|e| e.to_owned())?;
    let n = prep.preserved_prefix.len();
    assert_eq!(post[..n], pre[..n]);
    let notice_idx = post[..n]
        .iter()
        .position(|item| format!("{item:?}").contains("call_nested_between"))
        .ok_or("expected preserved nested unknown-effect notice")?;
    assert!(indices.generated_prefix.contains(&notice_idx));
    let output = post[..n]
        .iter()
        .position(|item| matches!(item, CodexInputItem::ToolOutput { .. }))
        .ok_or("missing preserved parent output")?;
    assert_eq!(
        indices.unknown_effects,
        parent_unknown.then_some(output).into_iter().collect()
    );
    Ok(())
}
