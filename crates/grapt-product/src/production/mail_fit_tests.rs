//! Agent mail is sized by the count admission judges its request on: the
//! target's calibration or provider-confirmed prefix, never raw bytes.
use super::*;
use crate::continuation::admission::{
    self, auto_compact_reached, estimate, fits, output_reserve, Accounting, Calibration,
    ConfirmedUsage, SessionCalibrations,
};
use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_types::CompactionTrigger::PolicyThreshold;

struct MailPlan {
    plan: ProductPlan,
    concrete: Arc<CountingTargets>,
    calibration: Calibration,
    _scratch: crate::continuation::TestContinuationScratch,
}

/// A plan over a Session whose history is unanswered earlier inputs of
/// `history` bytes each, on a target an earlier execution measured at 0.3
/// tokens per local unit (about 3.3 bytes a token, as byte tokenizers
/// charge), with `mail` queued for it.
fn mail_plan(label: &str, history: &[usize], mail: &[String]) -> Result<MailPlan, String> {
    mail_plan_on(label, history, mail, false)
}

/// [`mail_plan`], in trim recovery after a compaction made no progress when
/// `recovery` is set.
fn mail_plan_on(
    label: &str,
    history: &[usize],
    mail: &[String],
    recovery: bool,
) -> Result<MailPlan, String> {
    let concrete = targets(ProtocolFamily::ChatGptCodex)?;
    let target = concrete.issue().map_err(|error| error.to_string())?;
    let earlier: Vec<String> = history.iter().map(|bytes| "h".repeat(*bytes)).collect();
    let earlier: Vec<&str> = earlier.iter().map(String::as_str).collect();
    let (continuation, scratch) =
        DurableContinuation::with_prompts_for_test(label, &earlier, "hello")?;
    let continuation = if recovery {
        continuation.after_no_progress_for_test()?
    } else {
        continuation
    };
    continuation.queue_agent_mail_for_test(mail)?;
    let owner: SessionId = format!("ses_{label}").parse().map_err(|_| "session")?;
    let sessions = SessionCalibrations::default();
    let primer = estimate_request(&Arc::new(grapt_extensions::mcp::PublishedTools::default()))?;
    let units = estimate(&primer).map_err(|error| format!("{error:?}"))?;
    let mut accounting = Accounting::for_session(sessions.clone(), owner.clone());
    accounting
        .estimate(&primer, &target, None)
        .map_err(|error| format!("{error:?}"))?;
    accounting.admitted(&grapt_types::PhysicalAttemptId::new(label).ok_or("attempt")?);
    accounting
        .estimate(&primer, &target, Some(units * 3 / 10))
        .map_err(|error| format!("{error:?}"))?;
    let calibration = accounting.calibration_for(&target).ok_or("calibration")?;
    let step = StepNumber::new(1).ok_or("step")?;
    let plan = ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::ChatGptCodex,
            first_target: Some(target),
            targets: concrete.clone(),
        },
        "hello".into(),
        cache_key(label)?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation,
        step,
    )
    .with_session_calibration(sessions, owner)
    .with_compaction(grapt_extensions::compaction_config::CompactionSettings::default());
    Ok(MailPlan {
        plan,
        concrete,
        calibration,
        _scratch: scratch,
    })
}

impl MailPlan {
    /// Plan in a `window`-token model: the request and the mail it offers.
    fn at(
        &mut self,
        window: u64,
    ) -> Result<
        (
            grapt_runtime::PlannedAttempt,
            grapt_session::inbox::operation_mail::OperationMailBatch,
        ),
        String,
    > {
        self.concrete.context_tokens.store(window, Ordering::SeqCst);
        let step = StepNumber::new(1).ok_or("step")?;
        let planned = self
            .plan
            .plan(step, 1, HistoryGeneration::new(1))
            .map_err(|error| error.detail)?;
        let mail = planned.operation_mail.clone().ok_or("mail was withheld")?;
        let input = admission::input(&planned.request);
        let offered = &input[input.len() - mail.contents().len()..];
        assert!(
            offered
                .iter()
                .zip(mail.contents())
                .all(|(item, content)| matches!(item,
                CodexInputItem::Message(InputMessage { role: MessageRole::User, content: sent })
                    if sent == content)),
            "the request does not end in the mail it offers"
        );
        Ok((planned, mail))
    }

    /// The count admission judges `request` at: this target's calibration.
    fn judged(&self, request: &ProviderRequest) -> Result<u64, String> {
        self.calibration
            .tokens(estimate(request).map_err(|error| format!("{error:?}"))?)
            .map_err(|error| format!("{error:?}"))
    }
}

/// The smallest window admitting `tokens` beside `request`: below both the
/// universal ceiling and the window less the output reserve and headroom.
fn admitting_window(request: &ProviderRequest, tokens: u64) -> u64 {
    (tokens..)
        .find(|window| {
            fits(tokens, output_reserve(request, *window), *window)
                && !auto_compact_reached(Some(tokens), *window, None)
        })
        .unwrap_or(u64::MAX)
}

/// Whether a batch offers an excerpt: its quote header names the part sent.
fn excerpted(batch: &grapt_session::inbox::operation_mail::OperationMailBatch) -> bool {
    batch.contents().first().is_some_and(|text| {
        text.lines()
            .next()
            .is_some_and(|header| header.contains("(first "))
    })
}

fn without_mail(request: &ProviderRequest, mail: usize) -> ProviderRequest {
    let mut base = request.clone();
    let input = admission::input_mut(&mut base);
    input.truncate(input.len() - mail);
    base
}

fn messages(count: usize, bytes: usize) -> Vec<String> {
    (0..count)
        .map(|index| format!("{index}{}", "m".repeat(bytes - 1)))
        .collect()
}

/// A Session using 40% of a 200K window holds far more bytes than tokens. Raw
/// bytes put its request past the window, which once withheld every message,
/// even a one-byte excerpt, until compaction at 90%.
#[test]
fn a_calibrated_session_with_long_history_receives_its_mail_whole() -> Result<(), String> {
    let mut fixture = mail_plan("mail_history", &[130_000, 130_000], &messages(2, 8_000))?;
    let (planned, mail) = fixture.at(200_000)?;
    assert!(!excerpted(&mail) && mail.contents().len() == 2);
    let raw = estimate(&planned.request).map_err(|error| format!("{error:?}"))?;
    let reserve = output_reserve(&planned.request, 200_000);
    assert!(!fits(raw, reserve, 200_000), "raw bytes {raw} would fit");
    let used = fixture.judged(&planned.request)?;
    assert!((70_000..100_000).contains(&used), "{used} is not about 40%");
    assert_eq!(fixture.plan.context_admission(&planned), Ok(None));
    Ok(())
}

/// At the exact window where the whole batch stops fitting, the mail shrinks
/// and the request admission sends carries it; whichever of the output
/// reserve or the 90% ceiling binds.
#[test]
fn mail_shrinks_exactly_where_the_reserve_or_the_ceiling_binds() -> Result<(), String> {
    for (label, history, ceiling) in [
        ("mail_reserve", vec![130_000, 130_000], false),
        ("mail_ceiling", vec![200_000; 4], true),
    ] {
        let mut fixture = mail_plan(label, &history, &messages(2, 8_000))?;
        let (planned, mail) = fixture.at(10_000_000)?;
        assert_eq!(mail.contents().len(), 2);
        let whole = fixture.judged(&planned.request)?;
        let window = admitting_window(&planned.request, whole);
        let reserve = output_reserve(&planned.request, window - 1);
        assert_eq!(
            fits(whole, reserve, window - 1),
            ceiling,
            "{label}: the wrong bound binds"
        );
        assert_eq!(
            auto_compact_reached(Some(whole), window - 1, None),
            ceiling,
            "{label}"
        );
        let (planned, mail) = fixture.at(window)?;
        assert!(!excerpted(&mail) && mail.contents().len() == 2, "{label}");
        assert_eq!(fixture.plan.context_admission(&planned), Ok(None));
        let (planned, mail) = fixture.at(window - 1)?;
        assert!(mail.contents().len() == 1 && !excerpted(&mail), "{label}");
        assert_eq!(fixture.plan.context_admission(&planned), Ok(None));
    }
    Ok(())
}

/// When not even the shortest excerpt fits beside a request admission would
/// send, that excerpt is offered anyway and admission compacts for it. A
/// request never goes out while mail it was woken for waits, so a wait that
/// returned for that mail cannot spin.
#[test]
fn mail_that_cannot_fit_is_offered_smallest_and_compacts() -> Result<(), String> {
    let mut fixture = mail_plan("mail_compacts", &[130_000, 130_000], &messages(2, 8_000))?;
    let (planned, mail) = fixture.at(10_000_000)?;
    let base = without_mail(&planned.request, mail.contents().len());
    let window = admitting_window(&base, fixture.judged(&base)?);
    let (planned, mail) = fixture.at(window)?;
    assert!(excerpted(&mail), "{:?}", mail.contents());
    assert!(
        mail.contents()[0].starts_with("Agent message from ses_mail_sender (first 1 of 8000 bytes"),
        "{}",
        mail.contents()[0]
    );
    assert!(mail.contents()[0].contains("read_history"));
    assert_eq!(
        fixture.plan.context_admission(&planned),
        Ok(Some(PolicyThreshold))
    );
    // With room for it, an excerpt goes out and admission sends it.
    let (planned, mail) = fixture.at(admitting_window(&base, fixture.judged(&base)? + 400))?;
    assert!(excerpted(&mail));
    assert_eq!(fixture.plan.context_admission(&planned), Ok(None));
    Ok(())
}

fn queued_batch(
    fixture: &MailPlan,
) -> Result<grapt_session::inbox::operation_mail::OperationMailBatch, String> {
    let step = StepNumber::new(1).ok_or("step")?;
    let queued = fixture.plan.operation_mail(step);
    let queued = queued.map_err(|refusal| refusal.detail)?;
    Ok(queued.ok_or("queued mail batch")?)
}

fn codex_target() -> Result<ResolvedModelTarget, String> {
    let issued = targets(ProtocolFamily::ChatGptCodex)?.issue();
    issued.map_err(|error| error.to_string())
}

fn codex_request(target: &ResolvedModelTarget, input: Vec<CodexInputItem>) -> ProviderRequest {
    ProviderRequest::ChatGptCodex(grapt_provider::ChatGptCodexRequest {
        model: target.model_ref().clone(),
        input,
        prompt_cache_key: None,
        tools: Vec::new(),
        web_search: None,
        tool_choice: None,
        reasoning: Default::default(),
        turn: Default::default(),
    })
}

/// A provider compaction, then a user message of `text` bytes.
fn sealed(target: &ResolvedModelTarget, text: usize) -> Result<Vec<CodexInputItem>, String> {
    let model = target.model_ref();
    let artifact = serde_json::json!({"kind": "openai-compaction-v1", "binding": vec![0u8; 32],
        "item": {"type": "compaction", "id": "cmp_sealed", "encrypted_content": "c".repeat(200_000)}});
    let replay = grapt_provider::ProviderReplay::restore(
        model.provider().clone(),
        model.model().clone(),
        model.variant().cloned(),
        &artifact.to_string(),
    )
    .map_err(|error| error.to_string())?;
    Ok(vec![
        CodexInputItem::ProviderReplay(replay),
        user("h".repeat(text)),
    ])
}

fn user(content: String) -> CodexInputItem {
    CodexInputItem::Message(InputMessage {
        role: MessageRole::User,
        content,
    })
}

/// Without usage, mail is packed against the whole request a unit per byte:
/// beside a 26 KB envelope a 32 KB message is excerpted in a 64K window,
/// though admission would send it whole. Where an envelope alone passes the
/// window at a unit per byte, mail is sized as admission judges the request
/// carrying it (the fixed envelope on the densest bound, history and mail a
/// unit per byte), not let through up to the history read bound: a small
/// batch fits, one past the window does not, by both counts.
#[test]
fn uncalibrated_mail_is_charged_as_admission_charges_it() -> Result<(), String> {
    use crate::production::context_trim::{ByteCharge, ContextAdmission};
    let target = codex_target()?;
    let history = user("h".repeat(2_000));
    let mut gate = ContextAdmission::default();
    gate.compactable_items = 1;
    gate.byte_charged = ByteCharge::of([&history]);
    gate.envelope_fills_window = true;
    let fit = |input: &str, budget| {
        let request = codex_request(&target, vec![history.clone(), user(input.to_owned())]);
        let fit = gate
            .mail_fit(&request, &target, None, None, budget)
            .map_err(|error| format!("{error:?}"))?
            .ok_or("mail sizing")?;
        Ok::<_, String>((request, fit))
    };
    let (_, roomy) = fit(&"f".repeat(26_000), 65_536)?;
    let whole = vec!["m".repeat(32_000)];
    assert!(roomy.admits(&[]) && !roomy.admits(&whole));
    assert!(roomy.by_admission().admits(&whole));
    let (request, packed) = fit(&"f".repeat(40_000), 32_768)?;
    let (small, large) = (vec!["m".repeat(2_000)], vec!["m".repeat(30_000)]);
    assert!(!packed.admits(&[]));
    let fit = packed.by_admission();
    assert!(fit.admits(&[]) && fit.admits(&small) && !fit.admits(&large));
    for (mail, admitted) in [(&small, true), (&large, false)] {
        let mut sent = request.clone();
        admission::input_mut(&mut sent).extend(mail.iter().cloned().map(user));
        assert_eq!(fit.admits_request(&sent), admitted);
    }
    Ok(())
}

/// With nothing compactable, mail is still charged a unit per byte: packing
/// charges the whole first request so, and admission charges the mail so
/// beside the rest on the densest bound, so 64 KB of mail beside a 5 KB
/// input never reads as fitting a 32K window.
#[test]
fn first_turn_mail_is_charged_a_unit_per_byte() -> Result<(), String> {
    use crate::production::context_trim::{ByteCharge, ContextAdmission};
    let target = codex_target()?;
    let mut gate = ContextAdmission::default();
    gate.byte_charged = Some(ByteCharge::default());
    let request = codex_request(&target, vec![user("f".repeat(5_000))]);
    let fit = gate
        .mail_fit(&request, &target, None, None, 32_768)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("mail sizing")?;
    let (small, large) = (vec!["m".repeat(2_000)], vec!["m".repeat(64_000)]);
    assert!(fit.admits(&small) && !fit.admits(&large));
    let admitted = fit.by_admission();
    assert!(admitted.admits(&small) && !admitted.admits(&large));
    let mut sent = request.clone();
    admission::input_mut(&mut sent).extend(large.iter().cloned().map(user));
    assert!(!admitted.admits_request(&sent));
    Ok(())
}

/// A first request's mail is never packed below what admission charges it:
/// a provisional count scaled from another target's ratio charges the mail
/// below its bytes, so packing on it alone chose batches admission refused.
#[test]
fn provisional_first_turn_mail_is_packed_as_admission_charges_it() -> Result<(), String> {
    use crate::production::context_trim::{ByteCharge, ContextAdmission};
    let gate = ContextAdmission::default();
    let mail = Some(ByteCharge {
        units: 30_000,
        images: 0,
    });
    let judge = |packing| {
        let (tokens, basis) = (12_000, admission::EstimateBasis::Provisional);
        let estimate = admission::Estimate { tokens, basis };
        (gate.judged_size(estimate, mail, packing, |_, _| Ok(1_000)))
            .map_err(|error| format!("{error:?}"))
    };
    assert_eq!(judge(false)?, 31_000);
    assert_eq!(judge(true)?, 31_000);
    Ok(())
}

/// A trimmed retry admission sends on the densest credit for a large
/// protected input records that same credit in its notice: the request and
/// its reserve come within the budget the Session's notice check holds
/// them to, where the envelope's credit alone would refuse the notice.
#[test]
fn an_admitted_trim_records_the_credit_admission_gave_it() -> Result<(), String> {
    use crate::production::context_trim::{notice_credit, ByteCharge, ContextAdmission};
    let target = codex_target()?;
    let history = user("h".repeat(1_000));
    let mut gate = ContextAdmission::default();
    gate.compactable_items = 1;
    gate.byte_charged = ByteCharge::of([&history]);
    gate.envelope_fills_window = true;
    let request = codex_request(&target, vec![history, user("f".repeat(60_000))]);
    let (encoding, budget) = (grapt_provider::RequestEncoding::default(), 32_768);
    let after = encoding
        .estimate(&request)
        .map_err(|error| error.to_string())?;
    let judged = (gate.admits_trimmed(&request, budget, after)).ok_or("not admitted")?;
    let reserve = u64::from(output_reserve(&request, budget));
    assert!(
        after + reserve > budget,
        "the envelope credit would suffice"
    );
    assert!(after + reserve <= budget + notice_credit(after, judged, 0));
    Ok(())
}

/// The provider confirmed 80K input tokens (40% of 200K) for a request of
/// 320K bytes. The next request repeats it, so mail is sized on that prefix,
/// exactly as admission judges the request that carries it; the ceiling reads
/// the provider's reported total, and the history read bound still holds.
#[test]
fn provider_confirmed_usage_sizes_mail_on_the_confirmed_prefix() -> Result<(), String> {
    use crate::production::context_trim::ContextAdmission;
    use grapt_engine::continuation::rows::MAX_CONTEXT_BYTES;
    let target = codex_target()?;
    let prior = codex_request(&target, vec![user("h".repeat(320_000))]);
    let mut gate = ContextAdmission::default();
    gate.compactable_items = 1;
    gate.accounting
        .estimate(&prior, &target, None)
        .map_err(|error| format!("{error:?}"))?;
    gate.accounting
        .admitted(&grapt_types::PhysicalAttemptId::new("attempt_prior").ok_or("attempt")?);
    let next = codex_request(
        &target,
        vec![
            user("h".repeat(320_000)),
            CodexInputItem::AssistantResponseStart,
            CodexInputItem::Message(InputMessage {
                role: MessageRole::Assistant,
                content: "done".into(),
            }),
        ],
    );
    let confirmed = |context| ConfirmedUsage {
        input: Some(80_000),
        context: Some(context),
    };
    let fit = gate
        .mail_fit(&next, &target, None, Some(confirmed(81_000)), 200_000)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("mail sizing")?;
    let raw = estimate(&next).map_err(|error| format!("{error:?}"))?;
    assert!(!fits(raw, output_reserve(&next, 200_000), 200_000));
    let mail = vec!["m".repeat(20_000)];
    assert!(fit.admits(&[]) && fit.admits(&mail));
    let mut sent = next.clone();
    admission::input_mut(&mut sent).extend(mail.iter().cloned().map(user));
    assert!(fit.admits_request(&sent));
    let judged = gate
        .accounting
        .judge(&sent, &target, Some(80_000))
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(
        judged.basis,
        crate::continuation::admission::EstimateBasis::ConfirmedPrefix
    );
    // At the confirmed ratio the suffix scales by 1/4: 400K bytes of mail
    // pass the window less its reserve and headroom, 380K do not.
    assert!(!fit.admits(&["m".repeat(400_000)]));
    assert!(fit.admits(&["m".repeat(380_000)]));
    // A retained context the provider reports at 90% compacts regardless.
    let full = gate
        .mail_fit(&next, &target, None, Some(confirmed(180_000)), 200_000)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("mail sizing")?;
    assert!(!full.admits(&[]));
    // The history read bound holds even where the window would not bind.
    let wide = gate
        .mail_fit(&next, &target, None, Some(confirmed(81_000)), 100_000_000)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("mail sizing")?;
    let past = vec!["m".repeat(MAX_CONTEXT_BYTES)];
    assert!(wide.exceeds_read_bound(&past) && !wide.admits(&past));
    assert!(!wide.exceeds_read_bound(&mail) && wide.admits(&mail));
    Ok(())
}

/// A reported total too small for the request it answers does not stand in for
/// the ceiling: mail that would compact the turn is refused, as by admission.
#[test]
fn an_under_reported_total_lets_no_mail_past_the_ceiling() -> Result<(), String> {
    let target = codex_target()?;
    let error = |error| format!("{error:?}");
    let prior = codex_request(&target, vec![user("h".repeat(100_000))]);
    let mut gate = crate::production::context_trim::ContextAdmission::default();
    gate.compaction.model_auto_compact_token_limit = Some(40_000);
    (gate.accounting.estimate(&prior, &target, None)).map_err(error)?;
    gate.accounting
        .admitted(&grapt_types::PhysicalAttemptId::new("attempt_under").ok_or("attempt")?);
    let mail = vec!["m".repeat(100_000)];
    for (total, admitted) in [(1, false), (25_100, true)] {
        let confirmed = ConfirmedUsage {
            input: Some(25_000),
            context: Some(total),
        };
        let fit = gate.mail_fit(&prior, &target, None, Some(confirmed), 200_000);
        let fit = fit.map_err(error)?.ok_or("mail sizing")?;
        assert!(fit.admits(&[]));
        assert_eq!(fit.admits(&mail), admitted, "{total}");
    }
    Ok(())
}

/// A request admission compacts anyway carries only the mail that keeps it
/// within the history read bound: past it admission refuses the request as a
/// failed compaction, and the turn stops where it should have compacted.
#[test]
fn mail_beside_a_request_that_compacts_stays_within_the_read_bound() -> Result<(), String> {
    let queued = messages(8, 60_000);
    let mut fixture = mail_plan("mail_bound", &[261_600; 15], &queued)?;
    let (planned, mail) = fixture.at(200_000)?;
    let mut whole = without_mail(&planned.request, mail.contents().len());
    admission::input_mut(&mut whole).extend(queued.into_iter().map(user));
    assert!(
        admission::exceeds_read_bound(&whole),
        "the whole batch fits"
    );
    assert!(
        mail.contents().len() == 4 && !excerpted(&mail),
        "{} offered",
        mail.contents().len()
    );
    assert!(!admission::exceeds_read_bound(&planned.request));
    assert_eq!(
        fixture.plan.context_admission(&planned),
        Ok(Some(PolicyThreshold))
    );
    Ok(())
}

/// Trim recovery keeps mail in the tail it protects, which no trim shrinks.
/// A batch that tail cannot hold shrinks to what recovery's own encoded
/// count fits, so recovery sends rather than compacting again for mail.
#[test]
fn trim_recovery_excerpts_a_queued_batch_its_request_cannot_hold() -> Result<(), String> {
    let mut fixture = mail_plan_on("mail_trim", &[], &messages(8, 60_000), true)?;
    let (planned, mail) = fixture.at(100_000_000)?;
    assert_eq!(mail.contents().len(), 8);
    let base = without_mail(&planned.request, mail.contents().len());
    let encoding = fixture.plan.request_encoding();
    let size = encoding
        .estimate(&base)
        .map_err(|error| error.to_string())?;
    // Room beside the request for an excerpt, never for one whole message.
    let (planned, mail) = fixture.at(trim_window(&base, size + 30_000))?;
    assert!(excerpted(&mail), "{} offered", mail.contents().len());
    assert_eq!(fixture.plan.context_admission(&planned), Ok(None));
    Ok(())
}

/// Trim recovery judges mail against the request as trimming will leave
/// it: dropping older exchanges makes room for an excerpt, never for more
/// than the protected tail can hold, exactly as the trim itself then finds.
#[test]
fn trim_recovery_sizes_mail_against_the_trimmed_request() -> Result<(), String> {
    use crate::production::context_trim::ContextAdmission;
    use std::collections::BTreeSet;
    let target = codex_target()?;
    let mut input = vec![user("anchor".into())];
    for turn in 0..6 {
        input.extend([
            user(format!("{turn}{}", "o".repeat(30_000))),
            CodexInputItem::AssistantResponseStart,
            CodexInputItem::Message(InputMessage {
                role: MessageRole::Assistant,
                content: "a".repeat(30_000),
            }),
        ]);
    }
    let protected_from = input.len();
    input.push(user("hello".into()));
    let request = codex_request(&target, input);
    let boundary = || RequestBoundary {
        history_start: 0,
        protected_from,
        turn_end: protected_from + 1,
        shortened_retained_users: BTreeSet::new(),
        provenance: Default::default(),
        overlay: Vec::new(),
        unknown_notices: Vec::new(),
        mail: Vec::new(),
    };
    let encoding = grapt_provider::RequestEncoding::default();
    let error = |error: &dyn std::fmt::Display| error.to_string();
    let floor = crate::context_projection::floor(
        &request,
        0,
        protected_from,
        &crate::context_projection::Provenance::default(),
        crate::history_notices::CONTEXT_TRIM_LABEL,
        &encoding,
    )
    .map_err(|e| error(&e))?;
    let floor = encoding.estimate(&floor).map_err(|e| error(&e))?;
    let budget = trim_window(&request, floor + 30_000);
    let fit = ContextAdmission::default()
        .trim_fit(&request, &boundary(), budget, encoding.clone())
        .ok_or("trim sizing")?;
    let whole = vec!["m".repeat(60_000)];
    let excerpt = vec!["m".repeat(1_000)];
    assert!(!fit.admits(&whole) && fit.admits(&excerpt));
    for (mail, trimmed) in [(&whole, false), (&excerpt, true)] {
        let mut sent = request.clone();
        admission::input_mut(&mut sent).extend(mail.iter().cloned().map(user));
        let outcome = ContextAdmission::default()
            .trim_request(
                &mut sent,
                &mut boundary(),
                true,
                Some(budget),
                encoding.clone(),
            )
            .map_err(|refusal| refusal.detail)?;
        assert_eq!(outcome, trimmed);
    }
    Ok(())
}

/// The smallest window whose trim recovery limit reaches `limit`.
fn trim_window(request: &ProviderRequest, limit: u64) -> u64 {
    (limit..)
        .find(|window| {
            let reserve = u64::from(output_reserve(request, *window));
            window
                .saturating_sub(reserve)
                .saturating_sub(admission::HEADROOM)
                .saturating_sub(1)
                .min((window * 9 / 10).saturating_sub(1))
                >= limit
        })
        .unwrap_or(u64::MAX)
}

/// Mail that makes a request repeat a longer one the provider confirmed is
/// judged on that confirmed count, which incremental sizing of the shorter
/// base leaves out: it is not cut for a count admission never reads.
#[test]
fn mail_restoring_a_confirmed_request_is_judged_on_its_confirmed_prefix() -> Result<(), String> {
    use crate::production::context_trim::ContextAdmission;
    let target = codex_target()?;
    let mail = vec!["m".repeat(100_000)];
    let base = codex_request(&target, sealed(&target, 100_000)?);
    let mut prior = base.clone();
    admission::input_mut(&mut prior).extend(mail.iter().cloned().map(user));
    let mut gate = ContextAdmission::default();
    gate.compactable_items = 1;
    gate.accounting
        .estimate(&prior, &target, None)
        .map_err(|error| format!("{error:?}"))?;
    gate.accounting
        .admitted(&grapt_types::PhysicalAttemptId::new("attempt_longer").ok_or("attempt")?);
    // The provider charged the compaction less than its own density, which an
    // incremental count keeps to; only the repeated prefix reads that.
    let confirmed = ConfirmedUsage {
        input: Some(55_000),
        context: None,
    };
    let fit = gate
        .mail_fit(&base, &target, None, Some(confirmed), 85_000)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("mail sizing")?;
    assert!(fit.admits(&[]) && !fit.admits(&mail));
    let mut request = base.clone();
    let start = admission::input(&request).len();
    assert!(fit.admits_sent(&mut request, start, &mail));
    assert_eq!(admission::input(&request).len(), start);
    Ok(())
}

/// When even the smallest excerpt does not fit but a retrieval reference
/// does, the reference is offered fitted instead of failing the turn; with
/// no `read_history` the smallest excerpt is still offered unfitted.
#[test]
fn mail_falls_back_to_a_retrieval_reference_when_no_excerpt_fits() -> Result<(), String> {
    let fixture = mail_plan("mail_reference", &[], &messages(2, 8_000))?;
    let batch = queued_batch(&fixture)?;
    let only_reference = |contents: &[String]| {
        contents
            .iter()
            .all(|text| text.starts_with("[Agent mail omitted"))
    };
    let (offered, fitted) =
        crate::production::coding_request::mail::fit_within(batch.clone(), true, only_reference)
            .map_err(|refusal| refusal.detail)?;
    assert!(fitted, "retrieval reference should fit");
    assert_eq!(offered.contents().len(), 1);
    let reference = &offered.contents()[0];
    assert!(reference.contains("read_history"), "{reference}");
    // The reference names the retained singleton's own body size.
    assert!(reference.contains("8000 bytes"), "{reference}");
    assert!(!excerpted(&offered), "{reference}");
    let (offered, fitted) =
        crate::production::coding_request::mail::fit_within(batch, false, only_reference)
            .map_err(|refusal| refusal.detail)?;
    assert!(!fitted && excerpted(&offered), "{:?}", offered.contents());
    Ok(())
}

/// When there is no removable history, a message that already fits the
/// untrimmed request must not be excerpted just because the trim notice
/// would push the projected floor past the limit.
#[test]
fn trim_fit_admits_untrimmed_mail_without_paying_the_trim_notice() -> Result<(), String> {
    use crate::production::context_trim::ContextAdmission;
    use std::collections::BTreeSet;
    let target = codex_target()?;
    let request = codex_request(&target, vec![user("hello".into())]);
    let boundary = RequestBoundary {
        history_start: 0,
        protected_from: 0,
        turn_end: 1,
        shortened_retained_users: BTreeSet::new(),
        provenance: Default::default(),
        overlay: Vec::new(),
        unknown_notices: Vec::new(),
        mail: Vec::new(),
    };
    let encoding = grapt_provider::RequestEncoding::default();
    let error = |error: &dyn std::fmt::Display| error.to_string();
    let mail = vec!["m".repeat(4_000)];
    let mut untrimmed = request.clone();
    admission::input_mut(&mut untrimmed).extend(mail.iter().cloned().map(user));
    let exact = encoding.estimate(&untrimmed).map_err(|e| error(&e))?;
    let mut floored = crate::context_projection::floor(
        &request,
        0,
        0,
        &crate::context_projection::Provenance::default(),
        crate::history_notices::CONTEXT_TRIM_LABEL,
        &encoding,
    )
    .map_err(|e| error(&e))?;
    admission::input_mut(&mut floored).extend(mail.iter().cloned().map(user));
    let floored_size = encoding.estimate(&floored).map_err(|e| error(&e))?;
    assert!(floored_size > exact);
    let budget = trim_window(&request, exact);
    let fit = ContextAdmission::default()
        .trim_fit(&request, &boundary, budget, encoding)
        .ok_or("trim sizing")?;
    assert!(fit.admits(&mail));
    Ok(())
}

/// Even when the shorter base alone fails incremental admission, a batch
/// whose shorter prefix restores a confirmed longer request must keep that
/// fitting prefix instead of falling through to the read-bound-only branch.
#[test]
fn confirmed_prefix_recovers_shorter_batch_when_base_fails_incremental() -> Result<(), String> {
    use crate::production::context_trim::ContextAdmission;
    let queued = vec!["m".repeat(50_000), "n".repeat(60_000)];
    let fixture = mail_plan("mail_prior_base", &[], &queued)?;
    let batch = queued_batch(&fixture)?;
    assert_eq!(batch.contents().len(), 2);
    let first = batch.contents()[0].clone();
    let target = codex_target()?;
    let base = codex_request(&target, sealed(&target, 100_000)?);
    let mut prior = base.clone();
    admission::input_mut(&mut prior).push(user(first.clone()));
    let mut gate = ContextAdmission::default();
    gate.compactable_items = 1;
    gate.accounting
        .estimate(&prior, &target, None)
        .map_err(|error| format!("{error:?}"))?;
    gate.accounting
        .admitted(&grapt_types::PhysicalAttemptId::new("attempt_prior_short").ok_or("attempt")?);
    let confirmed = ConfirmedUsage {
        input: Some(45_000),
        context: None,
    };
    let fit = gate
        .mail_fit(&base, &target, None, Some(confirmed), 71_000)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("mail sizing")?;
    assert!(!fit.admits(&[]));
    assert!(fit.may_repeat_prior(batch.contents()));
    let mut request = base.clone();
    let start = admission::input(&request).len();
    let (offered, fitted) = crate::production::coding_request::mail::fit_with_mail_fit(
        batch,
        false,
        &fit,
        &mut request,
        start,
    )
    .map_err(|refusal| refusal.detail)?;
    assert!(fitted, "the confirmed single-message prefix should fit");
    assert_eq!(offered.contents(), &[first]);
    Ok(())
}

/// The wire byte breakdown partitions a request with system instructions,
/// tool schemas, conversation history and tool results into non-zero
/// categories whose sum is the total, without changing the request.
#[test]
fn wire_byte_breakdown_counts_each_category() -> Result<(), String> {
    use grapt_provider::{CodexToolText, ToolDefinition, ToolInputFormat};
    let target = codex_target()?;
    let mut request = codex_request(
        &target,
        vec![
            CodexInputItem::Message(InputMessage {
                role: MessageRole::System,
                content: "system instructions".into(),
            }),
            user("hello".into()),
            CodexInputItem::Message(InputMessage {
                role: MessageRole::Assistant,
                content: "hi there".into(),
            }),
            CodexInputItem::ToolOutput {
                call: grapt_types::ToolCallId::new("call_1").ok_or("call id")?,
                output: CodexToolText::try_new("tool result bytes".into())
                    .map_err(|_| "tool text")?,
                is_error: false,
            },
        ],
    );
    if let ProviderRequest::ChatGptCodex(codex) = &mut request {
        codex.tools.push(ToolDefinition {
            input_format: ToolInputFormat::Json,
            name: "read".into(),
            description: Some("Read a file".into()),
            input_schema: "{\"type\":\"object\"}".into(),
        });
    }
    let before = request.clone();
    let breakdown = crate::production::context_trim::wire_byte_breakdown(&request);
    assert_eq!(request, before, "breakdown must not mutate the request");
    assert_eq!(breakdown.system_bytes, "system instructions".len());
    assert_eq!(breakdown.history_bytes, "hello".len() + "hi there".len());
    assert_eq!(breakdown.tool_results_bytes, "tool result bytes".len());
    assert_eq!(
        breakdown.tools_bytes,
        "read".len() + "Read a file".len() + "{\"type\":\"object\"}".len()
    );
    assert!(
        breakdown.system_bytes > 0
            && breakdown.tools_bytes > 0
            && breakdown.history_bytes > 0
            && breakdown.tool_results_bytes > 0
    );
    assert_eq!(
        breakdown.estimated_payload_bytes,
        breakdown.system_bytes
            + breakdown.tools_bytes
            + breakdown.history_bytes
            + breakdown.tool_results_bytes
    );
    Ok(())
}
