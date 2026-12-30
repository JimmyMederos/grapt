//! CONTEXT-QUALITY-01 J02: calibrated local estimates.
//!
//! A calibration scales only locally estimated units by the same target's own
//! confirmed usage. It never exceeds the byte bound, never crosses a target,
//! and never replaces a confirmed prefix.

use super::sizing::SUMMARY_OUTPUT_RESERVE;
use super::*;
use grapt_provider::{InputMessage, MessageRole};

fn coding(content: &str) -> Result<ProviderRequest, String> {
    let target = test_projection_target()?;
    Ok(ProviderRequest::ChatGptCodex(
        grapt_provider::ChatGptCodexRequest {
            model: target.model_ref().clone(),
            input: vec![CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: content.to_owned(),
            })],
            prompt_cache_key: None,
            tools: Vec::new(),
            web_search: None,
            tool_choice: None,
            reasoning: Default::default(),
            turn: Default::default(),
        },
    ))
}

fn appended(request: &ProviderRequest, content: String) -> Result<ProviderRequest, String> {
    let mut next = request.clone();
    let ProviderRequest::ChatGptCodex(codex) = &mut next else {
        return Err("fixture family".into());
    };
    codex.input.push(CodexInputItem::Message(InputMessage {
        role: MessageRole::Assistant,
        content,
    }));
    Ok(next)
}

fn attempt(name: &str) -> Result<grapt_types::PhysicalAttemptId, String> {
    grapt_types::PhysicalAttemptId::new(name).ok_or_else(|| "attempt".to_owned())
}

fn session(name: &str) -> Result<grapt_types::SessionId, String> {
    name.parse().map_err(|_| "session".to_owned())
}

fn admit_coding(
    accounting: &mut Accounting,
    request: &ProviderRequest,
    target: &grapt_types::ResolvedModelTarget,
    id: &str,
) -> Result<(), String> {
    accounting
        .estimate(request, target, None)
        .map_err(|error| format!("{error:?}"))?;
    accounting.admitted(&attempt(id)?);
    Ok(())
}

/// A request confirmed at around half its window fits at the observed ratio,
/// while the packing margin would have compacted it.
#[test]
fn cq_the_admitted_count_is_the_observed_ratio_not_the_packing_margin() -> Result<(), String> {
    let target = test_projection_target()?;
    for (units, confirmed) in [(216_500, 106_000), (209_006, 104_503)] {
        let request = coding(&"x".repeat(units - 320))?;
        let units = units as u64;
        assert_eq!(estimate(&request), Ok(units));
        let mut accounting = Accounting::default();
        admit_coding(&mut accounting, &request, &target, "cq-f17")?;
        let counted = accounting
            .estimate(&request, &target, Some(confirmed))
            .map_err(|error| format!("{error:?}"))?;
        let calibration =
            Calibration::new(TargetKey::new(&target), confirmed, units).ok_or("calibration")?;
        assert_eq!(calibration.tokens(units), Ok(confirmed));
        let packed = calibration
            .charge(units)
            .map_err(|error| format!("{error:?}"))?;
        assert_eq!(packed, confirmed * 2);
        assert_eq!(counted.tokens, confirmed);
        assert!(fits(counted.tokens, SUMMARY_OUTPUT_RESERVE, 200_000));
        assert!(!fits(packed, SUMMARY_OUTPUT_RESERVE, 200_000));

        let slot = DiagnosisSlot::default();
        slot.record_request(&request, 0)
            .map_err(|error| format!("{error:?}"))?;
        slot.record_calibration(Some(calibration));
        slot.record_tokens(counted.tokens, Some(confirmed));
        let warm = appended(&request, "summarize the conversation above".into())?;
        assert_eq!(slot.warm_summary_overflow(&warm, 200_000), Ok(None));
    }
    Ok(())
}

/// 4064 content bytes plus framing: 4384 estimated units; 1200 confirmed
/// tokens is an ordinary 3.65 bytes per token.
const PRIOR_CONFIRMED: u64 = 1200;

fn prior() -> Result<ProviderRequest, String> {
    coding(&"x".repeat(4064))
}

#[test]
fn cq_the_suffix_is_judged_at_the_confirmed_ratio_and_never_above_bytes() -> Result<(), String> {
    let target = test_projection_target()?;
    let prior = prior()?;
    let raw = estimate(&prior).map_err(|error| format!("{error:?}"))?;
    assert_eq!(raw, 4384);
    let mut accounting = Accounting::default();
    admit_coding(&mut accounting, &prior, &target, "cq-prior")?;

    let small = appended(&prior, "done".into())?;
    // 68 suffix units at 1200/4384 tokens per unit, rounded up.
    assert_eq!(
        accounting.estimate(&small, &target, Some(PRIOR_CONFIRMED)),
        Ok(Estimate {
            tokens: PRIOR_CONFIRMED + 19,
            basis: EstimateBasis::ConfirmedPrefix,
        })
    );
    let large = appended(&prior, "y".repeat(40_000))?;
    let suffix = 40_064u64;
    let counted = accounting
        .estimate(&large, &target, Some(PRIOR_CONFIRMED))
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(
        counted.tokens,
        PRIOR_CONFIRMED + (suffix * PRIOR_CONFIRMED).div_ceil(raw)
    );
    assert!(
        counted.tokens < raw + suffix,
        "calibration did not lower the count"
    );

    // A ratio above one half would count more than a byte per unit; the
    // byte bound caps it. Here the provider confirmed fewer tokens than the
    // local estimate, so neither count reaches its units. The packing bound
    // still applies its margin, because Grapt is filling a budget there, not
    // judging a request.
    let dense = Calibration::new(TargetKey::new(&target), 3000, raw).ok_or("calibration")?;
    assert_eq!(dense.tokens(suffix), Ok((suffix * 3000).div_ceil(raw)));
    assert_eq!(dense.charge(suffix), Ok(suffix));
    assert_eq!(dense.tokens(0), Ok(0));
    assert_eq!(dense.charge(0), Ok(0));
    // A provider confirming more tokens than Grapt estimated caps both at the
    // units, so calibration never counts above the byte bound.
    let sparse = Calibration::new(TargetKey::new(&target), 4000, 1000).ok_or("calibration")?;
    assert_eq!(sparse.tokens(500), Ok(500));
    assert_eq!(sparse.charge(500), Ok(500));
    Ok(())
}

#[test]
fn cq_a_changed_prefix_is_calibrated_but_not_discounted() -> Result<(), String> {
    let target = test_projection_target()?;
    let prior = prior()?;
    let rebuilt = coding(&"z".repeat(2_000))?;
    let full = estimate(&rebuilt).map_err(|error| format!("{error:?}"))?;
    for (confirmed, tokens, basis) in [
        (None, full, EstimateBasis::Estimated),
        (Some(0), full, EstimateBasis::Estimated),
        (Some(547), full, EstimateBasis::Estimated),
        (
            Some(PRIOR_CONFIRMED),
            (full * PRIOR_CONFIRMED).div_ceil(4384),
            EstimateBasis::Calibrated,
        ),
    ] {
        let mut accounting = Accounting::default();
        admit_coding(&mut accounting, &prior, &target, "cq-rebuilt")?;
        assert_eq!(
            accounting.estimate(&rebuilt, &target, confirmed),
            Ok(Estimate { tokens, basis }),
            "{confirmed:?}"
        );
    }
    assert_eq!(EstimateBasis::Calibrated.name(), "estimated");
    assert!(Calibration::new(TargetKey::new(&target), 548, 4384).is_some());
    assert!(Calibration::new(TargetKey::new(&target), 547, 4384).is_none());
    Ok(())
}

#[test]
fn cq_calibration_follows_its_session_and_target_into_the_next_execution() -> Result<(), String> {
    let target = test_projection_target()?;
    let sessions = SessionCalibrations::default();
    let owner = session("ses_cq_calibrated")?;
    let prior = prior()?;
    let mut first = Accounting::for_session(sessions.clone(), owner.clone());
    admit_coding(&mut first, &prior, &target, "cq-first-execution")?;
    first
        .estimate(
            &appended(&prior, "done".into())?,
            &target,
            Some(PRIOR_CONFIRMED),
        )
        .map_err(|error| format!("{error:?}"))?;

    // A later prompt opens a new execution with no prior request of its own.
    let fresh = coding(&"n".repeat(8_000))?;
    let full = estimate(&fresh).map_err(|error| format!("{error:?}"))?;
    let mut next = Accounting::for_session(sessions.clone(), owner);
    assert_eq!(
        next.estimate(&fresh, &target, None),
        Ok(Estimate {
            tokens: (full * PRIOR_CONFIRMED).div_ceil(4384),
            basis: EstimateBasis::Calibrated,
        })
    );
    // Another issuance of the target (a new model/route/account binding) is
    // judged provisionally at this ratio until its own usage arrives; another
    // Session starts from the byte bound.
    let replacement = test_projection_target()?;
    assert_eq!(
        next.estimate(&fresh, &replacement, None),
        Ok(Estimate {
            tokens: (full * PRIOR_CONFIRMED).div_ceil(4384),
            basis: EstimateBasis::Provisional,
        })
    );
    let mut other = Accounting::for_session(sessions, session("ses_cq_other")?);
    assert_eq!(
        other.estimate(&fresh, &target, None).map(|e| e.basis),
        Ok(EstimateBasis::Estimated)
    );
    Ok(())
}

#[test]
fn cq_session_calibrations_stay_bounded() -> Result<(), String> {
    let target = test_projection_target()?;
    let sessions = SessionCalibrations::default();
    for index in 0..=MAX_CALIBRATED_SESSIONS {
        let calibration =
            Calibration::new(TargetKey::new(&target), 1200, 4384).ok_or("calibration")?;
        sessions.update(&session(&format!("ses_cq_bound_{index:04}"))?, |shared| {
            shared.calibration = Some(calibration)
        });
    }
    assert_eq!(super::lock(&sessions.0).len(), MAX_CALIBRATED_SESSIONS);
    assert!(sessions
        .get(&session(&format!(
            "ses_cq_bound_{MAX_CALIBRATED_SESSIONS:04}"
        ))?)
        .0
        .is_some());
    Ok(())
}

/// A 128 000-token window: input fits below this with the 16 384 output
/// reserve and Grapt's headroom.
const WINDOW: u64 = 128_000;
/// About 60% of that window, confirmed by the provider for a 280 000-byte
/// request: 3.65 bytes per token, as in [`PRIOR_CONFIRMED`].
const LONG_CONFIRMED: u64 = 76_800;

/// An execution whose last admitted request was `long` on `target`.
fn long_session(
    sessions: &SessionCalibrations,
    owner: &grapt_types::SessionId,
    target: &grapt_types::ResolvedModelTarget,
    long: &ProviderRequest,
) -> Result<(), String> {
    let mut first = Accounting::for_session(sessions.clone(), owner.clone());
    admit_coding(&mut first, long, target, "cq-long-execution")?;
    Ok(())
}

/// The next prompt opens a new execution. Its first request repeats the last
/// one exactly and adds the answer and the new input, so only that addition
/// is estimated. A session at 60% of its window must not compact: the request
/// is judged at the ratio the provider charged for the prefix it repeats.
#[test]
fn cq_a_new_execution_is_counted_from_the_confirmed_count_of_the_request_it_repeats(
) -> Result<(), String> {
    let target = test_projection_target()?;
    let sessions = SessionCalibrations::default();
    let owner = session("ses_cq_seeded")?;
    let long = coding(&"x".repeat(280_000))?;
    let prior = estimate(&long).map_err(|error| format!("{error:?}"))?;
    long_session(&sessions, &owner, &target, &long)?;

    let mut next = Accounting::for_session(sessions, owner);
    assert_eq!(
        next.previous_attempt(),
        Some(&attempt("cq-long-execution")?),
        "the new execution must find the last admitted attempt"
    );
    let request = appended(&appended(&long, "done".into())?, "n".repeat(2_000))?;
    let full = estimate(&request).map_err(|error| format!("{error:?}"))?;
    let seeded = next
        .estimate(&request, &target, Some(LONG_CONFIRMED))
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(seeded.basis, EstimateBasis::ConfirmedPrefix);
    assert_eq!(
        seeded.tokens,
        LONG_CONFIRMED + ((full - prior) * LONG_CONFIRMED).div_ceil(prior)
    );
    let reserve = output_reserve(&request, u64::MAX);
    assert!(fits(seeded.tokens, reserve, WINDOW));
    // The packing margin on the whole request would have compacted this
    // session; the judged count does not. That difference is the defect this
    // seam closes, so the witness holds both sides of it.
    let packed = Calibration::new(TargetKey::new(&target), LONG_CONFIRMED, prior)
        .ok_or("calibration")?
        .charge(full)
        .map_err(|error| format!("{error:?}"))?;
    assert!(!fits(packed, reserve, WINDOW));
    Ok(())
}

/// When the new request does not repeat the last one, the prior confirmed
/// count no longer describes a prefix: the estimate falls back to the
/// calibrated whole request.
#[test]
fn cq_changed_history_falls_back_to_calibration() -> Result<(), String> {
    let target = test_projection_target()?;
    let long = coding(&"x".repeat(280_000))?;
    let prior = estimate(&long).map_err(|error| format!("{error:?}"))?;
    let owner = session("ses_cq_fallback")?;
    for (label, prefix) in [
        ("compacted", "summary of the earlier work".to_owned()),
        ("edited", format!("y{}", "x".repeat(279_999))),
    ] {
        let sessions = SessionCalibrations::default();
        long_session(&sessions, &owner, &target, &long)?;
        let mut next = Accounting::for_session(sessions, owner.clone());
        let request = appended(&coding(&prefix)?, "n".repeat(2_000))?;
        let full = estimate(&request).map_err(|error| format!("{error:?}"))?;
        assert_eq!(
            next.estimate(&request, &target, Some(LONG_CONFIRMED)),
            Ok(Estimate {
                tokens: (full * LONG_CONFIRMED).div_ceil(prior).min(full),
                basis: EstimateBasis::Calibrated,
            }),
            "{label}"
        );
    }
    Ok(())
}

#[test]
fn cq_output_reserve_is_the_bound_the_request_actually_asks_for() -> Result<(), String> {
    let codex = prior()?;
    assert_eq!(output_reserve(&codex, u64::MAX), OUTPUT_RESERVE);
    let ProviderRequest::ChatGptCodex(template) = codex else {
        return Err("fixture family".into());
    };
    let bound = |value| grapt_provider::MaxOutputTokens::new(value).ok_or("bound");
    let mut anthropic =
        ProviderRequest::AnthropicMessages(grapt_provider::AnthropicMessagesRequest {
            web_search: None,
            uncached_system_suffix: None,
            effort: grapt_provider::EffortPolicy::default(),
            model: template.model.clone(),
            messages: template.input.clone(),
            max_tokens: bound(8192)?,
            instruction_mode: grapt_provider::AnthropicInstructionMode::CurrentPrefix,
            thinking: None,
            prompt_cache: grapt_provider::AnthropicPromptCache::StablePrefix {
                conversation: grapt_types::PromptCacheTtl::FiveMinutes,
            },
            tools: Vec::new(),
            tool_choice: None,
        });
    assert_eq!(output_reserve(&anthropic, u64::MAX), 8192);
    let before_suffix = estimate(&anthropic).map_err(|error| format!("{error:?}"))?;
    let ProviderRequest::AnthropicMessages(request) = &mut anthropic else {
        return Err("fixture family".into());
    };
    request.uncached_system_suffix = Some("Session ID: cache04".into());
    assert_eq!(
        estimate(&anthropic).map_err(|error| format!("{error:?}"))?,
        before_suffix + "Session ID: cache04".len() as u64 + 64
    );
    for (max, reserve) in [(None, OUTPUT_RESERVE), (Some(bound(1000)?), 1000)] {
        let responses = ProviderRequest::OpenAiResponses(grapt_provider::OpenAiResponsesRequest {
            model: template.model.clone(),
            input: template.input.clone(),
            prompt_cache_key: None,
            max_output_tokens: max,
            tools: Vec::new(),
            web_search: None,
            tool_choice: None,
        });
        assert_eq!(output_reserve(&responses, u64::MAX), reserve);
        let compatible =
            ProviderRequest::OpenAiCompatible(grapt_provider::OpenAiCompatibleRequest {
                reasoning_replay: Default::default(),
                prompt_cache: grapt_provider::CompatiblePromptCache::Off,
                model: template.model.clone(),
                messages: template.input.clone(),
                max_tokens: max,
                tools: Vec::new(),
                tool_choice: None,
                routing_session: None,
            });
        assert_eq!(output_reserve(&compatible, u64::MAX), reserve);
        // A 32K window reserves a quarter of itself for an unnamed bound and
        // a named bound in full.
        let small = if max.is_some() { reserve } else { 8_000 };
        assert_eq!(output_reserve(&compatible, 32_000), small);
    }
    Ok(())
}

/// A compaction a plan reaches before admission records a calibration still
/// judges the rebuilt request at the target's measured ratio.
#[test]
fn a_new_plan_keeps_the_calibration_its_compaction_reads() -> Result<(), String> {
    let target = test_projection_target()?;
    let slot = DiagnosisSlot::default();
    let request = prior()?;
    slot.record_request(&request, 0)
        .map_err(|error| format!("{error:?}"))?;
    let history = vec![CodexInputItem::Message(InputMessage {
        role: MessageRole::Assistant,
        content: "s".repeat(10_000),
    })];
    let full = 256u64 + 10_000 + 64;
    assert_eq!(
        slot.rebuilt_estimate(&history, u64::MAX),
        Ok(Some((full, OUTPUT_RESERVE)))
    );
    slot.record_calibration(Calibration::new(TargetKey::new(&target), 1200, 4384));
    slot.clear();
    slot.record_request(&request, 0)
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(
        slot.rebuilt_estimate(&history, u64::MAX),
        Ok(Some(((full * 1200).div_ceil(4384), OUTPUT_RESERVE)))
    );
    let kept = |slot: &DiagnosisSlot| {
        super::lock(&slot.0)
            .calibration
            .as_ref()
            .map(|held| held.provisional)
    };
    slot.retarget(&target);
    assert_eq!(kept(&slot), Some(false), "its own target's ratio stays");
    // A target switched mid-execution reads the kept ratio only provisionally.
    slot.clear();
    slot.retarget(&test_projection_target()?);
    assert_eq!(
        kept(&slot),
        Some(true),
        "another target's ratio was believed"
    );
    Ok(())
}

/// Replay the calibrated rule over the pinned cohort corpus: every coding
/// request's provider-measured input, against what admission would charge.
#[test]
fn cq_pinned_corpus_is_never_under_counted_and_is_counted_closer() -> Result<(), String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/context-quality/estimator-corpus.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("pinned corpus {} is required: {error}", path.display()));
    let corpus: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    assert_eq!(corpus["schema"], "context-quality-estimator-corpus/v1");
    let target = test_projection_target()?;
    let (mut before, mut after) = (Vec::new(), Vec::new());
    let mut judged_ratio = Vec::new();
    for (case, rows) in corpus["cases"].as_object().ok_or("cases")? {
        let mut previous: Option<(u64, u64)> = None;
        for row in rows.as_array().ok_or("rows")? {
            if row[1] != "coding" {
                continue;
            }
            let (Some(estimated), Some(measured)) = (row[2].as_u64(), row[3].as_u64()) else {
                continue;
            };
            let exact = row[4].as_bool() == Some(true);
            let prior = row[5].as_u64();
            let calibration = previous.and_then(|(estimated, measured)| {
                Calibration::new(TargetKey::new(&target), measured, estimated)
            });
            let (old, charged, judged) = match (exact, previous, prior, &calibration) {
                (true, Some((prior_estimate, _)), Some(prior), Some(calibration)) => {
                    let suffix = estimated.checked_sub(prior_estimate).ok_or("suffix")?;
                    let charged = calibration.charge(suffix).map_err(|e| format!("{e:?}"))?;
                    let judged = calibration.tokens(suffix).map_err(|e| format!("{e:?}"))?;
                    (prior + suffix, prior + charged, prior + judged)
                }
                (_, _, _, Some(calibration)) => {
                    let charged = calibration
                        .charge(estimated)
                        .map_err(|e| format!("{e:?}"))?;
                    let judged = calibration
                        .tokens(estimated)
                        .map_err(|e| format!("{e:?}"))?;
                    (estimated, charged, judged)
                }
                _ => (estimated, estimated, estimated),
            };
            // The packing bound is the conservative one: it never under-counts,
            // so content Grapt fills a budget with cannot overflow it.
            assert!(
                charged >= measured,
                "{case} ordinal {}: packed {charged} below measured {measured}",
                row[0]
            );
            // The judging count is never above the packing bound and never
            // above the uncalibrated estimate.
            assert!(
                judged <= charged,
                "{case} ordinal {}: judged {judged} above packed {charged}",
                row[0]
            );
            assert!(
                judged <= old,
                "{case} ordinal {}: calibration raised a count",
                row[0]
            );
            before.push(old as f64 / measured as f64);
            after.push(charged as f64 / measured as f64);
            judged_ratio.push(judged as f64 / measured as f64);
            previous = Some((estimated, measured));
        }
    }
    assert_eq!(after.len(), 222, "corpus coding rows");
    let median = |ratios: &mut Vec<f64>| {
        ratios.sort_by(f64::total_cmp);
        ratios[ratios.len() / 2]
    };
    let (old, new, judged) = (
        median(&mut before),
        median(&mut after),
        median(&mut judged_ratio),
    );
    println!(
        "corpus count/measured median: byte-bound {old:.3}, packed {new:.3}, judged {judged:.3}"
    );
    assert!(new < old, "calibration did not tighten the median");
    // Judging at the observed ratio is closer to what the provider charged
    // than the conservative packing bound, which is what admission reads.
    assert!(judged < new, "the judging count did not tighten the median");
    Ok(())
}

/// SC-COMPACT-01: the summary history is sized by inverting the calibrated
/// charge, so a payload that fills it is still admitted, and an uncalibrated
/// window keeps one byte per token.
#[test]
fn a_summary_history_fills_what_the_calibrated_charge_admits() -> Result<(), String> {
    let target = test_projection_target()?;
    // 1000 confirmed tokens for 3500 estimated bytes: 3.5 bytes per token.
    let calibration = Calibration::new(TargetKey::new(&target), 1000, 3500).ok_or("calibration")?;
    for tokens in [1u64, 4096, 483_616, 1_000_000] {
        let bytes = calibration.within(tokens);
        let charged = calibration.charge(bytes).map_err(|e| format!("{e:?}"))?;
        assert!(
            charged <= tokens,
            "{bytes} bytes charge {charged} over {tokens}"
        );
        let over = calibration
            .charge(bytes + 2)
            .map_err(|e| format!("{e:?}"))?;
        assert!(
            over > tokens || bytes == tokens,
            "{bytes} bytes leave the window unfilled"
        );
    }
    assert_eq!(calibration.within(483_616), 846_328);
    let dense = Calibration::new(TargetKey::new(&target), 3000, 3000).ok_or("calibration")?;
    assert_eq!(
        dense.within(10_000),
        10_000,
        "a history is never held below a byte per token"
    );
    let slot = DiagnosisSlot::default();
    assert_eq!(
        slot.summary_bytes(500_000),
        500_000 - DiagnosisSlot::SUMMARY_RESERVE
    );
    Ok(())
}

/// SC-COMPACT-01 fix 2: a structural refusal plans no request, so it stands
/// on the request the previous plan sent, with that plan's calibration; on
/// row A its absence sent every compaction to the cold, uncached summary.
#[test]
fn a_structural_refusal_reuses_only_the_request_last_sent() -> Result<(), String> {
    let target = test_projection_target()?;
    let sent = coding("the request the provider received")?;
    let calibration = Calibration::new(TargetKey::new(&target), 1000, 3500).ok_or("calibration")?;
    let slot = DiagnosisSlot::default();

    // A plan records its request and calibration; the attempt is sent.
    slot.clear();
    slot.record_request(&sent, 0)
        .map_err(|e| format!("{e:?}"))?;
    slot.record_calibration(Some(calibration.clone()));
    slot.sent();
    // The next plan refuses at a structural bound before planning a request.
    slot.clear();
    assert!(slot.coding_request().is_none());
    slot.reuse_previous_request();
    assert_eq!(slot.coding_request(), Some(sent.clone()));
    assert_eq!(slot.summary_bytes(1_016_384), calibration.within(1_000_000));
    // The plan after that compaction never sees it again.
    slot.clear();
    slot.reuse_previous_request();
    assert!(
        slot.coding_request().is_none(),
        "a reused request outlived its refusal"
    );

    // A request refused at the threshold was never sent: it is not reused.
    slot.clear();
    slot.record_request(&coding("refused at the threshold")?, 0)
        .map_err(|e| format!("{e:?}"))?;
    slot.clear();
    slot.reuse_previous_request();
    assert!(
        slot.coding_request().is_none(),
        "an unsent request was reused"
    );

    // A plan that records its own request keeps it.
    slot.clear();
    slot.record_request(&sent, 0)
        .map_err(|e| format!("{e:?}"))?;
    slot.sent();
    slot.clear();
    let own = coding("this plan's own request")?;
    slot.record_request(&own, 0).map_err(|e| format!("{e:?}"))?;
    slot.reuse_previous_request();
    assert_eq!(slot.coding_request(), Some(own));
    Ok(())
}

fn reasoning_replay(
    target: &grapt_types::ResolvedModelTarget,
    id: &str,
) -> Result<CodexInputItem, String> {
    let model = target.model_ref();
    let artifact = serde_json::json!({
        "kind": "openai-reasoning-v1",
        "item": {"type": "reasoning", "id": id, "summary": [], "encrypted_content": "e".repeat(60_000)},
        "binding": vec![0u8; 32],
    });
    grapt_provider::ProviderReplay::restore(
        model.provider().clone(),
        model.model().clone(),
        model.variant().cloned(),
        &artifact.to_string(),
    )
    .map(CodexInputItem::ProviderReplay)
    .map_err(|error| error.to_string())
}

/// About a megabyte of reasoning replay beside 100K units of text, confirmed
/// at a count only the text explains, still calibrates: within the ratios text
/// is measured at, which a later request without that replay is judged at.
#[test]
fn a_megabyte_of_reasoning_replay_does_not_skew_the_calibration() -> Result<(), String> {
    let target = test_projection_target()?;
    let mut request = coding(&"x".repeat(100_000))?;
    let text = estimate(&request).map_err(|error| format!("{error:?}"))?;
    let ProviderRequest::ChatGptCodex(codex) = &mut request else {
        return Err("fixture family".into());
    };
    for index in 0..17 {
        codex
            .input
            .push(reasoning_replay(&target, &format!("rs_cal_{index}"))?);
    }
    let full = estimate(&request).map_err(|error| format!("{error:?}"))?;
    assert!(full > 1024 * 1024, "the fixture carries {full} units");
    let confirmed = text / 4;
    let mut accounting = Accounting::default();
    admit_coding(&mut accounting, &request, &target, "cal-reasoning")?;
    accounting
        .estimate(&request, &target, Some(confirmed))
        .map_err(|error| format!("{error:?}"))?;
    let calibration = accounting
        .calibration_for(&target)
        .ok_or("the reasoning replay made the confirmed count implausible")?;
    let least = text * 3 / 16;

    let later = coding(&"y".repeat(100_000))?;
    let judged = accounting
        .estimate(&later, &target, None)
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(judged.basis, EstimateBasis::Calibrated);
    assert_eq!(calibration.tokens(text), Ok(judged.tokens));
    assert!((least..=confirmed).contains(&judged.tokens), "{judged:?}");
    Ok(())
}

/// The read bound counts content bytes. A request the reader admitted just
/// under it is estimated even though its per-item framing passes it; content
/// past the bound is still refused.
#[test]
fn a_request_admitted_under_the_byte_bound_is_not_refused_for_its_framing() -> Result<(), String> {
    use crate::continuation::rows::MAX_CONTEXT_BYTES as BOUND;
    let target = test_projection_target()?;
    let mut admitted = coding(&"u".repeat(1000))?;
    if let ProviderRequest::ChatGptCodex(codex) = &mut admitted {
        let item = codex.input.first().cloned().ok_or("fixture input")?;
        codex.input.resize(BOUND / 1000, item);
    }
    let units = estimate(&admitted).map_err(|error| format!("{error:?}"))?;
    assert!(
        units > BOUND as u64,
        "the fixture's framing stays within the bound"
    );
    let mut accounting = Accounting::default();
    assert!(accounting.estimate(&admitted, &target, None).is_ok());
    let over = appended(&admitted, "u".repeat(1000))?;
    assert!(matches!(
        accounting.estimate(&over, &target, None),
        Err(ContextFailure::CompactionFailed)
    ));
    // Leading system instructions assembled around history just under the bound
    // must not trigger a false compaction failure.
    let mut with_system = admitted.clone();
    if let ProviderRequest::ChatGptCodex(codex) = &mut with_system {
        codex.input.insert(
            0,
            CodexInputItem::Message(InputMessage {
                role: MessageRole::System,
                content: "s".repeat(16 * 1024),
            }),
        );
    }
    assert!(accounting.estimate(&with_system, &target, None).is_ok());
    Ok(())
}

/// The smallest window `history` rebuilds the recorded request to fit.
fn smallest_rebuilt_window(
    slot: &DiagnosisSlot,
    history: &[CodexInputItem],
) -> Result<u64, String> {
    let fits_in = |budget: u64| -> Result<bool, String> {
        let (count, reserve) = slot
            .rebuilt_estimate(history, budget)
            .map_err(|error| format!("{error:?}"))?
            .ok_or("no recorded request")?;
        Ok(fits(count, reserve, budget))
    };
    let (mut low, mut high) = (1u64, 64 * 1024 * 1024);
    if !fits_in(high)? {
        return Err("history never fits".into());
    }
    while low < high {
        let middle = low + (high - low) / 2;
        if fits_in(middle)? {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    Ok(low)
}

/// A compaction is judged on the request send builds, not the bare history:
/// an opaque provider compaction that fits beside the instructions alone, but
/// not once the instruction update, unknown-effect notice and operation mail
/// send adds are counted, does not fit the rebuilt request, in tokens or in
/// body bytes.
#[test]
fn a_rebuilt_request_carries_what_send_adds_beyond_its_history() -> Result<(), String> {
    let target = test_projection_target()?;
    let slot = DiagnosisSlot::default();
    slot.record_encoding(grapt_provider::RequestEncoding::default());
    slot.record_request(&coding("instructions")?, 1)
        .map_err(|error| format!("{error:?}"))?;
    let state = serde_json::json!({"kind": "openai-compaction-v1", "binding": vec![0u8; 32],
        "item": {"type": "compaction", "id": "cmp_overlay", "encrypted_content": "c".repeat(24_000)}});
    let replay = grapt_provider::ProviderReplay::restore(
        target.model_ref().provider().clone(),
        target.model_ref().model().clone(),
        None,
        &state.to_string(),
    )
    .map_err(|error| error.to_string())?;
    let opaque = vec![
        CodexInputItem::ProviderReplay(replay),
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: "current input".into(),
        }),
    ];
    let bare_window = smallest_rebuilt_window(&slot, &opaque)?;
    let bare_bytes = slot
        .rebuilt_wire_bytes(&opaque)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("no encoding")?;
    let added = |label: &str| {
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: format!("[{label}] {}", "m".repeat(3_000)),
        })
    };
    slot.record_overlay(
        vec![added("instruction update"), added("unknown effect")],
        vec![added("operation mail")],
    );
    let (count, reserve) = slot
        .rebuilt_estimate(&opaque, bare_window)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("no recorded request")?;
    assert!(
        !fits(count, reserve, bare_window),
        "{count} + {reserve} fits {bare_window}: the overlay was not counted"
    );
    assert!(smallest_rebuilt_window(&slot, &opaque)? >= bare_window + 9_000);
    let full_bytes = slot
        .rebuilt_wire_bytes(&opaque)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("no encoding")?;
    assert!(
        full_bytes >= bare_bytes + 9_000,
        "{full_bytes} vs {bare_bytes}"
    );
    Ok(())
}

/// Operation mail goes beside a rebuilt history until its request is sent.
/// Sending reserves it as durable conversation, which the rebuilt history
/// then carries itself: counted there, it is never counted again beside it,
/// so a compaction after a provider overflow is not refused for mail twice.
#[test]
fn sent_operation_mail_is_counted_once_in_the_rebuilt_request() -> Result<(), String> {
    let slot = DiagnosisSlot::default();
    slot.record_encoding(grapt_provider::RequestEncoding::default());
    slot.record_request(&coding("instructions")?, 1)
        .map_err(|error| format!("{error:?}"))?;
    let user = |content: String| {
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content,
        })
    };
    let mail = user(format!("[operation mail] {}", "m".repeat(6_000)));
    let history = vec![user("current input".into())];
    let bytes = |history: &[CodexInputItem]| -> Result<u64, String> {
        slot.rebuilt_wire_bytes(history)
            .map_err(|error| format!("{error:?}"))?
            .ok_or_else(|| "no recorded request".to_owned())
    };
    let bare = bytes(&history)?;
    slot.record_overlay(Vec::new(), vec![mail.clone()]);
    let unsent = bytes(&history)?;
    assert!(
        unsent >= bare + 6_000,
        "{unsent} vs {bare}: mail not counted"
    );
    slot.sent();
    let mut durable = history.clone();
    durable.push(mail);
    assert_eq!(bytes(&durable)?, unsent, "durable mail was counted twice");
    assert_eq!(bytes(&history)?, bare);
    Ok(())
}

/// A trimmed request stands for no contiguous history, so nothing extends
/// it, but it still sizes what a compaction rebuilds: a cold summary after a
/// trimmed retry overflows is judged against it instead of finding no
/// snapshot at all.
#[test]
fn a_trimmed_request_sizes_a_rebuild_without_standing_for_history() -> Result<(), String> {
    let slot = DiagnosisSlot::default();
    slot.record_encoding(grapt_provider::RequestEncoding::default());
    let history = vec![CodexInputItem::Message(InputMessage {
        role: MessageRole::User,
        content: "current input".into(),
    })];
    assert!(slot
        .rebuilt_estimate(&history, 128_000)
        .map_err(|error| format!("{error:?}"))?
        .is_none());
    slot.record_sizing(&coding("instructions")?, 1, (Vec::new(), Vec::new()))
        .map_err(|error| format!("{error:?}"))?;
    slot.discard_partial_projection();
    assert!(slot.coding_request().is_none());
    assert!(slot.covered().is_none());
    assert!(slot
        .rebuilt_estimate(&history, 128_000)
        .map_err(|error| format!("{error:?}"))?
        .is_some());
    assert!(slot
        .rebuilt_wire_bytes(&history)
        .map_err(|error| format!("{error:?}"))?
        .is_some());
    // The next plan starts without it.
    slot.clear();
    assert!(slot
        .rebuilt_estimate(&history, 128_000)
        .map_err(|error| format!("{error:?}"))?
        .is_none());
    Ok(())
}

/// A plan refused before its request was built keeps its instructions and
/// tools, so a `/compact` it runs is judged with them. That envelope is no
/// request sent, one with too few items is not kept, and the next plan
/// starts without it.
#[test]
fn a_refused_plans_envelope_sizes_a_rebuild_but_is_no_request() -> Result<(), String> {
    let slot = DiagnosisSlot::default();
    slot.record_encoding(grapt_provider::RequestEncoding::default());
    let history = [user_message("summary".into())];
    let sized = |slot: &DiagnosisSlot| {
        (slot.rebuilt_wire_bytes(&history))
            .map(|bytes| bytes.is_some())
            .map_err(|error| format!("{error:?}"))
    };
    assert!(!sized(&slot)?);
    slot.record_envelope(coding("instructions")?, 2, Vec::new());
    assert!(!sized(&slot)?);
    slot.record_envelope(coding("instructions")?, 1, Vec::new());
    let base = slot
        .rebuilt_wire_bytes(&history)
        .map_err(|e| format!("{e:?}"))?;
    assert!(base.is_some());
    slot.record_envelope(
        coding("instructions")?,
        1,
        vec![user_message("extra overlay".into())],
    );
    let with_overlay = slot
        .rebuilt_wire_bytes(&history)
        .map_err(|e| format!("{e:?}"))?;
    assert!(with_overlay > base);
    assert!(slot.sent_request().is_none() && slot.covered().is_none());
    slot.clear();
    assert!(!sized(&slot)?);
    Ok(())
}

fn user_message(content: String) -> CodexInputItem {
    CodexInputItem::Message(InputMessage {
        role: MessageRole::User,
        content,
    })
}

/// An opaque provider compaction of `bytes` encrypted content, as the
/// fixture target's own Responses compaction replays it.
fn native_compaction(id: &str, bytes: usize) -> Result<CodexInputItem, String> {
    let target = test_projection_target()?;
    let state = serde_json::json!({"kind": "openai-compaction-v1", "binding": vec![0u8; 32],
        "item": {"type": "compaction", "id": id, "encrypted_content": "c".repeat(bytes)}});
    grapt_provider::ProviderReplay::restore(
        target.model_ref().provider().clone(),
        target.model_ref().model().clone(),
        None,
        &state.to_string(),
    )
    .map(CodexInputItem::ProviderReplay)
    .map_err(|error| error.to_string())
}

/// A large new result can leave only the request the provider last received
/// to extend. That request stands only for its history: what send adds
/// beside the rebuilt history is this plan's. Operation mail pending now and
/// a skipped hook's notice still go beside it, so a native rebuild that fits
/// only without them is refused, in tokens and in body bytes.
#[test]
fn a_fallback_to_the_previous_request_keeps_this_turns_overlay() -> Result<(), String> {
    let failure = |error: ContextFailure| format!("{error:?}");
    let previous = coding("instructions")?;
    let history = vec![
        native_compaction("cmp_fallback", 24_000)?,
        user_message("current input".into()),
    ];
    let slot = DiagnosisSlot::default();
    slot.record_encoding(grapt_provider::RequestEncoding::default());
    slot.record_request(&previous, 1).map_err(failure)?;
    slot.record_overlay(
        vec![user_message("[turn context] earlier turn".into())],
        vec![user_message("[operation mail] already sent".into())],
    );
    slot.sent();
    slot.clear();
    slot.record_encoding(grapt_provider::RequestEncoding::default());
    // This turn's request is too large to extend, and carries new mail and
    // a notice for a plugin whose context hook failed.
    slot.record_request(&coding(&"x".repeat(200_000))?, 1)
        .map_err(failure)?;
    let notice = user_message(format!(
        "[Harness notice: plugin a context hook failed] {}",
        "n".repeat(3_000)
    ));
    let mail = user_message(format!("[operation mail] {}", "m".repeat(6_000)));
    slot.record_overlay(vec![notice], vec![mail]);
    slot.retain_fitting_request(64_000)?;
    assert_eq!(
        slot.coding_request().map(|request| format!("{request:?}")),
        Some(format!("{previous:?}")),
        "the previous request was not the one kept"
    );
    // The same fallback with nothing beside its history.
    let bare = DiagnosisSlot::default();
    bare.record_encoding(grapt_provider::RequestEncoding::default());
    bare.record_request(&previous, 1).map_err(failure)?;
    let bytes = |slot: &DiagnosisSlot| -> Result<u64, String> {
        slot.rebuilt_wire_bytes(&history)
            .map_err(failure)?
            .ok_or_else(|| "no recorded request".to_owned())
    };
    let (carried, alone) = (bytes(&slot)?, bytes(&bare)?);
    assert!(
        carried >= alone + 9_000,
        "{carried} vs {alone}: this turn's mail and notice were lost"
    );
    let window = smallest_rebuilt_window(&slot, &history)?;
    assert!(
        window >= smallest_rebuilt_window(&bare, &history)? + 9_000,
        "the rebuild fits a window only its bare history fits"
    );
    Ok(())
}

/// Uncalibrated, ordinary admission charges every item's framing in local
/// units, and a recovery the encoded body. A rebuilt request is held to both:
/// beside native compactions, whose stored state and framing outweigh the
/// items they encode, and beside escape-heavy text, whose encoded bytes
/// outweigh its local units, the smallest window it fits is one where
/// ordinary admission and the encoded body both admit the request it becomes.
#[test]
fn a_rebuilt_request_fits_only_what_ordinary_admission_and_its_body_admit() -> Result<(), String> {
    let target = test_projection_target()?;
    let encoding = grapt_provider::RequestEncoding::default();
    let framed: Vec<_> = (0..60)
        .map(|index| native_compaction(&format!("cmp_framed_{index}"), 200))
        .chain(std::iter::once(Ok(user_message("current input".into()))))
        .collect::<Result<_, String>>()?;
    let escaped = vec![
        native_compaction("cmp_escaped", 2_000)?,
        user_message("\"\\\n".repeat(6_000)),
    ];
    for (framing_heavier, history) in [(true, framed), (false, escaped)] {
        let slot = DiagnosisSlot::default();
        slot.record_encoding(encoding.clone());
        let instructions = coding("instructions")?;
        slot.record_request(&instructions, 1)
            .map_err(|error| format!("{error:?}"))?;
        let mut rebuilt = instructions;
        input_mut(&mut rebuilt).extend(history.iter().cloned());
        let local = Accounting::default()
            .judge(&rebuilt, &target, None)
            .map_err(|error| format!("{error:?}"))?
            .tokens;
        let body = encoding
            .estimate_tokens(&rebuilt)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            local > body,
            framing_heavier,
            "{local} local vs {body} encoded"
        );
        let window = smallest_rebuilt_window(&slot, &history)?;
        let reserve = output_reserve(&rebuilt, window);
        assert!(
            fits(local, reserve, window),
            "ordinary admission refuses {local} in the {window}-token window the rebuild fit"
        );
        assert!(
            fits(body, reserve, window),
            "a recovery refuses {body} in the {window}-token window the rebuild fit"
        );
    }
    Ok(())
}

/// A text-only target is sent a notice where an image's pixels were. The
/// request a compaction rebuilds for it is prepared the same way, so the
/// retained image is sized as that notice and never refused for its pixels.
#[test]
fn a_rebuilt_request_is_sized_with_its_targets_image_input() -> Result<(), String> {
    use grapt_provider::{CodexToolText, ImageDetail, ImageMedia, InputImage, InputImages};
    let failure = |error: ContextFailure| format!("{error:?}");
    let image = InputImage::try_new(
        ImageMedia::Png,
        "YWJj".repeat(20_000),
        ImageDetail::Original,
        2048,
        2048,
    )
    .map_err(|error| error.to_string())?;
    let history = vec![CodexInputItem::ImageUser {
        text: CodexToolText::try_new("look".into()).map_err(|error| error.to_string())?,
        images: InputImages::try_new(vec![image]).map_err(|error| error.to_string())?,
    }];
    let text_only: InputNormaliser = Arc::new(|items: &mut [CodexInputItem]| {
        for item in items {
            if let CodexInputItem::ImageUser { text, .. } = item {
                *item = user_message(format!("{}\n[Image input omitted]", text.as_str()));
            }
        }
        Ok(())
    });
    let slot = DiagnosisSlot::default();
    slot.record_encoding(grapt_provider::RequestEncoding::default());
    slot.record_request(&coding("instructions")?, 1)
        .map_err(failure)?;
    let raw_bytes = slot
        .rebuilt_wire_bytes(&history)
        .map_err(failure)?
        .ok_or("no recorded request")?;
    let raw_window = smallest_rebuilt_window(&slot, &history)?;
    slot.record_input_normaliser(text_only);
    // The target is the plan's, so it outlasts the request into the next plan.
    slot.clear();
    slot.record_encoding(grapt_provider::RequestEncoding::default());
    slot.record_request(&coding("instructions")?, 1)
        .map_err(failure)?;
    let mut sent = history.clone();
    sent[0] = user_message("look\n[Image input omitted]".into());
    let sized = slot
        .rebuilt_wire_bytes(&history)
        .map_err(failure)?
        .ok_or("no recorded request")?;
    assert_eq!(
        Some(sized),
        slot.rebuilt_wire_bytes(&sent).map_err(failure)?,
        "the rebuilt image was not prepared for its target"
    );
    assert!(sized + 60_000 < raw_bytes, "{sized} vs {raw_bytes}");
    assert_eq!(
        smallest_rebuilt_window(&slot, &history)?,
        smallest_rebuilt_window(&slot, &sent)?
    );
    assert!(smallest_rebuilt_window(&slot, &history)? < raw_window);
    Ok(())
}

#[test]
fn small_window_summary_reserves_scale_monotonically() {
    let slot = DiagnosisSlot::default();
    let mut previous = 0u64;
    for window in [
        16_384, 16_385, 18_432, 20_480, 24_576, 32_767, 32_768, 65_536, 500_000,
    ] {
        let reserve = super::sizing::summary_output_reserve(window);
        let bytes = slot.summary_bytes(window);
        assert!(
            bytes >= previous,
            "summary_bytes regressed at {window}: {bytes} < {previous}"
        );
        assert!(
            bytes > 5_500,
            "16K+ window {window} must leave room for framing"
        );
        assert!(
            fits(bytes, reserve, window),
            "summary_bytes({window})={bytes} must fit beside reserve {reserve}"
        );
        previous = bytes;
    }
    assert_eq!(super::sizing::summary_output_reserve(16_384), 2_048);
    assert_eq!(super::sizing::summary_output_reserve(65_536), 8_192);
    assert_eq!(
        slot.summary_bytes(500_000),
        500_000 - DiagnosisSlot::SUMMARY_RESERVE
    );
}

#[test]
fn rebuild_filters_pre_cut_unknown_notices_and_minimum_excludes_mail() -> Result<(), String> {
    let slot = DiagnosisSlot::default();
    slot.record_encoding(grapt_provider::RequestEncoding::default());
    slot.record_request(&coding("instructions")?, 1)
        .map_err(|error| format!("{error:?}"))?;
    slot.record_overlay(Vec::new(), vec![user_message("pending mail ".repeat(400))]);
    slot.record_unknown_notices(vec![
        (5, user_message("pre-cut notice ".repeat(400))),
        (25, user_message("post-cut notice".into())),
    ]);
    let history = vec![user_message("objective".into())];
    let unfiltered = slot
        .rebuilt_wire_bytes_at(&history, None)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("unfiltered")?;
    let filtered = slot
        .rebuilt_wire_bytes_at(&history, Some(20))
        .map_err(|error| format!("{error:?}"))?
        .ok_or("filtered")?;
    assert!(
        filtered + 4_000 < unfiltered,
        "pre-cut unknown-effect notice was double-counted: {filtered} vs {unfiltered}"
    );
    let (with_mail, _) = slot
        .rebuilt_estimate_at(&history, Some(20), 128_000)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("rebuilt")?;
    let (minimum_only, _) = slot
        .protected_minimum_estimate(&history, Some(20), 128_000)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("minimum")?;
    assert!(
        minimum_only + 4_000 < with_mail,
        "protected minimum probe should exclude optional mail: {minimum_only} vs {with_mail}"
    );
    Ok(())
}

/// The next epoch's instructions stand in for this one's and for its updates,
/// as the hook that treated these leaves them.
#[test]
fn a_rebuild_opens_with_the_next_epochs_instructions() -> Result<(), String> {
    let failure = |error| format!("{error:?}");
    // `runtime` items close a layered prefix; the rest are instructions.
    let text = |text: &str| {
        let role = match text.starts_with("runtime") {
            true => MessageRole::RuntimeContext,
            false => MessageRole::System,
        };
        let content = text.into();
        CodexInputItem::Message(InputMessage { role, content })
    };
    let items = |texts: &[&str]| texts.iter().map(|item| text(item)).collect::<Vec<_>>();
    let slot = |opening: &[&str], overlay: &[&str]| -> Result<_, String> {
        let slot = DiagnosisSlot::default();
        slot.record_encoding(grapt_provider::RequestEncoding::default());
        let mut request = coding("")?;
        *input_mut(&mut request) = items(opening);
        input_mut(&mut request).push(user_message("old".into()));
        slot.record_request(&request, opening.len())
            .map_err(failure)?;
        slot.record_overlay(items(overlay), Vec::new());
        Ok(slot)
    };
    let older = ["rules", "date", "session"];
    let layered = ["rules", "base", "runtime facts"];
    let migrated = ["rules", "runtime date and session"];
    let updated = ["new rules", "base", "runtime facts"];
    let cases: [[&[&str]; 4]; 9] = [
        // Untouched, or with parts a hook put around them.
        [&older, &migrated, &older, &migrated],
        [
            &older,
            &migrated,
            &["before", "rules", "date", "session", "after"],
            &["before", "rules", "after", "runtime date and session"],
        ],
        // A hook's addition stands ahead of the closing runtime item.
        [
            &layered,
            &updated,
            &["rules", "base", "added", "runtime facts"],
            &["new rules", "base", "added", "runtime facts"],
        ],
        // What a hook dropped returns in the item that now holds it.
        [&older, &migrated, &["rules", "session"], &migrated],
        // An instruction that stays is one the hook drops or rewrites again.
        [
            &layered,
            &updated,
            &["rules", "runtime facts"],
            &["new rules", "runtime facts"],
        ],
        [
            &layered,
            &layered,
            &["rules", "edited", "runtime facts"],
            &["rules", "edited", "runtime facts"],
        ],
        // One that changes is counted beside what the hook made of the old.
        [
            &layered,
            &updated,
            &["edited", "base", "runtime facts"],
            &["edited", "new rules", "base", "runtime facts"],
        ],
        // A hook that left nothing, and a request that opened with nothing.
        [&older, &migrated, &[], &["runtime date and session"]],
        [&[], &migrated, &[], &migrated],
    ];
    for [open, next, hooked, rebuilt] in cases {
        let sized = slot(hooked, &["update", "notice"])?;
        sized.record_next_prefix(NextPrefix {
            open: items(open),
            next: items(next),
            absorbed: items(&["update"]),
        });
        let expected = slot(rebuilt, &["notice"])?;
        let history = [user_message("summary".into())];
        assert_eq!(
            sized.rebuilt_wire_bytes(&history).map_err(failure)?,
            expected.rebuilt_wire_bytes(&history).map_err(failure)?,
            "{hooked:?}"
        );
        let coding = lock(&sized.0).rebuildable().ok_or("no request")?;
        let opening = &input(&coding.request)[..coding.history_start];
        assert_eq!(opening, items(rebuilt));
    }
    Ok(())
}

/// A coding session at about 64% of its window: the text units, encrypted
/// reasoning and confirmed input of its last answered request.
const ANSWERED_TEXT: u64 = 543_584;
const ANSWERED_REASONING: usize = 340_000;
const ANSWERED: u64 = 164_802;
const REASONING_WINDOW: u64 = 258_400;

/// `text` with `ANSWERED_REASONING` bytes of encrypted reasoning beside it.
fn reasoned(target: &grapt_types::ResolvedModelTarget) -> Result<ProviderRequest, String> {
    let mut request = coding(&"x".repeat(usize::try_from(ANSWERED_TEXT - 320).unwrap_or(0)))?;
    for index in 0..ANSWERED_REASONING.div_ceil(60_000) {
        input_mut(&mut request).push(reasoning_replay(target, &format!("rs_anchor_{index}"))?);
    }
    let units = Units::of(&request).map_err(|error| format!("{error:?}"))?;
    // Beside the text: each reasoning item's own framing.
    assert!((ANSWERED_TEXT..ANSWERED_TEXT + 1_000).contains(&units.text));
    assert!(units.opaque >= ANSWERED_REASONING as u64);
    Ok(request)
}

fn compacts(estimate: &Estimate) -> bool {
    auto_compact_reached(Some(estimate.tokens), REASONING_WINDOW, None)
}

/// Every way of counting `request` agrees, and is within 5% of `expected`
/// without compacting.
fn counts_near(
    accounting: &mut Accounting,
    request: &ProviderRequest,
    target: &grapt_types::ResolvedModelTarget,
    (expected, basis): (u64, EstimateBasis),
) -> Result<(), String> {
    let error = |error: ContextFailure| format!("{error:?}");
    let judged = accounting.judge(request, target, None).map_err(error)?;
    let sized = accounting
        .suffix_sizing(request, target, None)
        .map_err(error)?
        .ok_or("sizing")?;
    assert_eq!(sized.with_messages(&[]).map_err(error)?.0, judged);
    let estimate = accounting.estimate(request, target, None).map_err(error)?;
    assert_eq!(estimate, judged);
    assert_eq!(estimate.basis, basis);
    assert!(
        estimate.tokens.abs_diff(expected) * 20 <= expected,
        "{} is not within 5% of {expected}",
        estimate.tokens
    );
    assert!(!compacts(&estimate), "{estimate:?} compacts");
    Ok(())
}

/// A request sent and never answered says nothing about its size. Its retry,
/// the next execution after an interrupt, the first request after a restart
/// and one whose tools changed are all sized from the last answer, never by
/// charging encrypted reasoning at the ratio measured on text.
#[test]
fn an_unanswered_request_leaves_the_last_answer_as_the_sizing_anchor() -> Result<(), String> {
    let failure = |error: ContextFailure| format!("{error:?}");
    let target = test_projection_target()?;
    let sessions = SessionCalibrations::default();
    let owner = session("ses_anchor")?;
    let answered = reasoned(&target)?;
    let mut accounting = Accounting::for_session(sessions.clone(), owner.clone());
    admit_coding(&mut accounting, &answered, &target, "anchor-answered")?;

    let mut next = appended(&answered, "tool output ".repeat(300))?;
    input_mut(&mut next).push(reasoning_replay(&target, "rs_anchor_new")?);
    let added = Units::of(&next)
        .and_then(|units| units.since(Units::of(&answered)?))
        .map_err(failure)?;
    let ratio = measured(ANSWERED, Units::of(&answered).map_err(failure)?)?;
    let expected = ANSWERED + ratio.units_tokens(added).map_err(failure)?;
    let first = accounting
        .estimate(&next, &target, Some(ANSWERED))
        .map_err(failure)?;
    assert_eq!(
        (first.tokens, first.basis),
        (expected, EstimateBasis::ConfirmedPrefix)
    );
    accounting.admitted(&attempt("anchor-dropped")?);
    let exact = (expected, EstimateBasis::ConfirmedPrefix);
    // The connection dropped, twice.
    for retry in ["anchor-retry-1", "anchor-retry-2"] {
        counts_near(&mut accounting, &next, &target, exact)?;
        assert_eq!(accounting.confirmed_input(&target), Some(ANSWERED));
        accounting.admitted(&attempt(retry)?);
    }
    // Interrupted: the next execution finds an unanswered last request.
    sessions.fold_last(&owner, |_| None);
    let mut resumed = Accounting::for_session(sessions.clone(), owner.clone());
    counts_near(&mut resumed, &next, &target, exact)?;
    // Restarted: only the durable notice is left.
    let mut notice = None;
    sessions.persist(&owner, |durable| {
        notice = Some(durable.clone());
        Ok::<_, String>(())
    })?;
    let restart = |notice| {
        let restarted = SessionCalibrations::default();
        restarted.restore(&owner, &target, || Ok::<_, String>(notice), |_| {});
        Accounting::for_session(restarted, owner.clone())
    };
    counts_near(&mut restart(notice.clone()), &next, &target, exact)?;
    // A changed tool list is another prefix: the whole request is scaled,
    // and the reasoning the answer already covered is not charged again.
    let mut retooled = next.clone();
    retooled.tools_mut().push(grapt_provider::ToolDefinition {
        input_format: grapt_provider::ToolInputFormat::Json,
        name: "added".into(),
        description: Some("d".repeat(2_000)),
        input_schema: "{}".into(),
    });
    let scaled = (expected, EstimateBasis::Calibrated);
    for mut accounting in [resumed, restart(notice.clone())] {
        counts_near(&mut accounting, &retooled, &target, scaled)?;
    }
    // An earlier build's notice names no request and no reasoning. It still
    // calibrates, and the replay is charged at least what it must cost.
    let legacy = notice.map(|notice| grapt_session::notice::TokenCalibration {
        anchor: None,
        ..notice
    });
    let estimate = restart(legacy)
        .estimate(&next, &target, None)
        .map_err(failure)?;
    assert_eq!(estimate.basis, EstimateBasis::Calibrated);
    assert!(estimate.tokens > expected && !compacts(&estimate));
    Ok(())
}

/// The kept answer never hides real growth: past the ceiling, whether by a
/// confirmed count or by what an unanswered request adds, it still compacts.
#[test]
fn a_request_above_the_ceiling_compacts_from_the_kept_answer() -> Result<(), String> {
    let failure = |error: ContextFailure| format!("{error:?}");
    let target = test_projection_target()?;
    let answered = reasoned(&target)?;
    for (confirmed, added) in [(ANSWERED, 400_000), (232_600, 10)] {
        let mut accounting = Accounting::default();
        admit_coding(&mut accounting, &answered, &target, "ceiling-answered")?;
        let next = appended(&answered, "t".repeat(added))?;
        accounting
            .estimate(&next, &target, Some(confirmed))
            .map_err(failure)?;
        accounting.admitted(&attempt("ceiling-dropped")?);
        let retry = accounting.estimate(&next, &target, None).map_err(failure)?;
        assert!(compacts(&retry), "{confirmed}+{added}: {retry:?}");
    }
    Ok(())
}

/// A count too small to be the whole input says nothing about its size. Any
/// number of them in a row, across an execution boundary too, neither
/// discounts the prefix, stands in for the ceiling nor displaces the last
/// credible answer, so a real overflow still compacts.
#[test]
fn under_reports_never_size_a_request_or_displace_a_credible_answer() -> Result<(), String> {
    let failure = |error: ContextFailure| format!("{error:?}");
    let target = test_projection_target()?;
    let under = ConfirmedUsage {
        input: Some(1),
        context: Some(1),
    };
    for credible in [None, Some(ANSWERED)] {
        let sessions = SessionCalibrations::default();
        let owner = session("ses_under")?;
        let mut accounting = Accounting::for_session(sessions.clone(), owner.clone());
        let mut request = reasoned(&target)?;
        admit_coding(&mut accounting, &request, &target, "under-first")?;
        let mut reported = credible;
        for round in 0..6 {
            if round == 3 {
                sessions.fold_last(&owner, |_| Some(1));
                accounting = Accounting::for_session(sessions.clone(), owner.clone());
            }
            let usage = accounting.credible_usage(under);
            assert_eq!((usage.input, usage.context), (None, None));
            // The growth past the ceiling arrives only at the end.
            let added = if round == 5 { 400_000 } else { 1_000 };
            request = appended(&request, "t".repeat(added))?;
            let read = reported.take().or(Some(1));
            let judged = accounting.judge(&request, &target, read).map_err(failure)?;
            let estimate = accounting
                .estimate(&request, &target, read)
                .map_err(failure)?;
            assert_eq!(judged, estimate);
            assert_eq!(accounting.confirmed_input(&target), credible);
            let ceiling = ceiling_size(usage.context, Some(estimate.tokens));
            let compacts = auto_compact_reached(ceiling, REASONING_WINDOW, None);
            match credible {
                Some(_) => {
                    assert_eq!(estimate.basis, EstimateBasis::ConfirmedPrefix);
                    assert_eq!(compacts, round == 5, "round {round}: {estimate:?}");
                }
                None => {
                    assert_eq!(estimate.basis, EstimateBasis::Estimated);
                    assert!(compacts, "round {round}: {estimate:?}");
                }
            }
            accounting.admitted(&attempt(&format!("under-{round}"))?);
        }
    }
    let plausible = ConfirmedUsage {
        input: Some(ANSWERED),
        context: Some(ANSWERED + 900),
    };
    let mut accounting = Accounting::default();
    admit_coding(&mut accounting, &reasoned(&target)?, &target, "credible")?;
    assert_eq!(accounting.credible_usage(plausible), plausible);
    Ok(())
}

fn measured(confirmed: u64, units: Units) -> Result<Calibration, String> {
    let target = TargetKey::new(&test_projection_target()?);
    let calibration = Calibration::new(target, confirmed, units.text).ok_or("calibration")?;
    Ok(calibration.beside(units.opaque))
}

/// A megabyte of reasoning the provider charged little for discounts neither
/// the compaction item that replaces it nor any other request's replay: a
/// rebuild too large for a small window is not admitted to it, and a request
/// never counts less for carrying more.
#[test]
fn reasoning_never_pays_for_an_unrelated_compaction_item() -> Result<(), String> {
    let failure = |error: ContextFailure| format!("{error:?}");
    let before = Units {
        text: 400_000,
        opaque: 1024 * 1024,
    };
    let item = native_compaction("cmp_unrelated", 256 * 1024 - 100)?;
    let floor = grapt_provider::opaque_tokens(256 * 1024 - 100);
    for confirmed in [80_000, 120_000, 300_000] {
        let calibration = measured(confirmed, before)?;
        let slot = DiagnosisSlot::default();
        slot.record_request(&coding("instructions")?, 1)
            .map_err(failure)?;
        slot.record_calibration(Some(calibration.clone()));
        let rebuilt = [user_message("s".repeat(110_000)), item.clone()];
        let (count, reserve) = slot
            .rebuilt_estimate(&rebuilt, 64_000)
            .map_err(failure)?
            .ok_or("no recorded request")?;
        assert!(count >= floor + 110_000 * 3 / 16, "{confirmed}: {count}");
        assert!(!fits(count, reserve, 64_000), "{confirmed}: {count}");
        let count = |text, opaque| {
            let units = calibration.units_tokens(Units { text, opaque });
            units.map_err(failure)
        };
        for step in 0..8 {
            let (text, opaque) = (step * 60_000, step * 150_000);
            assert!(count(text, opaque)? <= count(text + 60_000, opaque)?);
            assert!(count(text, opaque)? <= count(text, opaque + 150_000)?);
        }
        assert!(count(before.text, before.opaque)? >= confirmed);
    }
    Ok(())
}

/// Right after a provider compaction almost all of the confirmed count is the
/// compaction's. Text added next is still priced as text, not a token a byte,
/// and the measured request still counts all the provider confirmed.
#[test]
fn a_committed_compaction_leaves_the_text_ratio_stable() -> Result<(), String> {
    let failure = |error: ContextFailure| format!("{error:?}");
    let after = Units {
        text: 15_000,
        opaque: 256_000,
    };
    for confirmed in [51_000, 60_000, 90_000] {
        let calibration = measured(confirmed, after)?;
        let added = calibration.tokens(40_000).map_err(failure)?;
        assert!((7_500..=15_000).contains(&added), "{confirmed}: {added}");
        assert!(calibration.units_tokens(after).map_err(failure)? >= confirmed);
    }
    // Beside little replay the count stays the text's own, however dense.
    let dense = Units {
        text: 10_000,
        opaque: 100,
    };
    let text = measured(7_000, dense)?.tokens(10_000).map_err(failure)?;
    assert!((6_900..=7_000).contains(&text), "{text}");
    Ok(())
}

/// A 200 KiB provider compaction is priced as opaque state, not as 200 KiB of
/// text, with or without a calibration, so it does not refuse its own commit.
#[test]
fn a_large_provider_compaction_is_not_priced_as_text() -> Result<(), String> {
    let failure = |error: ContextFailure| format!("{error:?}");
    let target = test_projection_target()?;
    let history = [native_compaction("cmp_large", 200 * 1024)?];
    let measured = Calibration::new(TargetKey::new(&target), 30_000, 100_000)
        .ok_or("calibration")?
        .beside(0);
    for calibration in [None, Some(measured)] {
        let slot = DiagnosisSlot::default();
        slot.record_encoding(grapt_provider::RequestEncoding::default());
        slot.record_request(&coding("instructions")?, 1)
            .map_err(failure)?;
        slot.record_calibration(calibration);
        let (count, reserve) = slot
            .rebuilt_estimate(&history, 128_000)
            .map_err(failure)?
            .ok_or("no recorded request")?;
        assert!((38_400..42_000).contains(&count), "{count}");
        assert!(fits(count, reserve, 128_000));
    }
    Ok(())
}

#[test]
fn a_diagnosis_states_its_estimate_basis_confirmed_count_and_budget() {
    let mut diagnosis = AdmissionDiagnosis {
        trigger: grapt_types::CompactionTrigger::PolicyThreshold,
        estimate_basis: EstimateBasis::Calibrated,
        estimate: 268_000,
        budget: REASONING_WINDOW,
        confirmed: None,
        reasoning_omitted: None,
    };
    assert_eq!(
        diagnosis.to_string(),
        "estimate=268000 basis=calibrated budget=258400 confirmed_input=none"
    );
    diagnosis.confirmed = Some(ANSWERED);
    diagnosis.reasoning_omitted = Some(crate::continuation::rows::ReasoningOmission {
        items: 3,
        bytes: 180_000,
    });
    assert_eq!(
        diagnosis.to_string(),
        "estimate=268000 basis=calibrated budget=258400 confirmed_input=164802 \
         reasoning_replay_saturated=3 items/180000 bytes past 1048576"
    );
}
