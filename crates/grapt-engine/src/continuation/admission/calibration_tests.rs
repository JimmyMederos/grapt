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
            prompt_cache: grapt_provider::AnthropicPromptCache::StablePrefix,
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
/// at a count only the text explains, still calibrates: at the text's ratio,
/// which a later request without that replay is judged at.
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
    assert_eq!(calibration.tokens(text), Ok(confirmed));

    let later = coding(&"y".repeat(100_000))?;
    let judged = accounting
        .estimate(&later, &target, None)
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(judged.basis, EstimateBasis::Calibrated);
    assert_eq!(judged.tokens, confirmed);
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
