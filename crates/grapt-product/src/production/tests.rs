use crate::target_authority::TargetError;
use std::sync::atomic::{AtomicUsize, Ordering};

use grapt_runtime::AttemptPlan;
use grapt_types::{
    AccountId, BaseModelId, CredentialVersion, ModelCatalog, ModelCatalogRecord,
    ModelCatalogVersion, ModelFamilyId, ModelId, ModelRegistry, ModelRouteId, PolicyVersion,
    ProviderId, RoutingRequest, SessionId,
};

use super::*;
use grapt_provider::ToolName;

#[path = "mail_fit_tests.rs"]
mod mail_fit_tests;

pub(crate) fn projection_target() -> Result<ResolvedModelTarget, String> {
    targets(ProtocolFamily::AnthropicMessages)?
        .issue()
        .map_err(|error| error.to_string())
}

pub(crate) fn projection_targets(
    family: ProtocolFamily,
) -> Result<Arc<dyn ProductTargetAuthority>, String> {
    Ok(targets(family)?)
}

/// The projection targets serving one named model.
pub(crate) fn projection_targets_for_model(
    family: ProtocolFamily,
    provider: &str,
    model: &str,
) -> Result<Arc<dyn ProductTargetAuthority>, String> {
    Ok(targets_for(family, provider, model)?)
}

/// The projection targets with the model window `tokens`.
pub(crate) fn projection_targets_with_window(
    family: ProtocolFamily,
    tokens: u64,
) -> Result<Arc<dyn ProductTargetAuthority>, String> {
    projection_targets_with_window_and_images(family, tokens, false)
}

/// The projection targets with the model window `tokens` and image support flag.
pub(crate) fn projection_targets_with_window_and_images(
    family: ProtocolFamily,
    tokens: u64,
    images: bool,
) -> Result<Arc<dyn ProductTargetAuthority>, String> {
    let concrete = targets(family)?;
    concrete.context_tokens.store(tokens, Ordering::SeqCst);
    concrete.image_capable.store(images, Ordering::SeqCst);
    Ok(concrete)
}

struct CountingTargets {
    family: ProtocolFamily,
    provider: ProviderId,
    model: ModelId,
    route: ModelRouteId,
    registry: ModelRegistry,
    issued: AtomicUsize,
    context_tokens: std::sync::atomic::AtomicU64,
    output_limit: std::sync::atomic::AtomicU32,
    server_bounded: std::sync::atomic::AtomicBool,
    image_capable: std::sync::atomic::AtomicBool,
}

impl ProductTargetAuthority for CountingTargets {
    fn model_output_limit(&self) -> Result<grapt_provider::MaxOutputTokens, OutputLimitError> {
        grapt_provider::MaxOutputTokens::new(self.output_limit.load(Ordering::SeqCst))
            .ok_or(OutputLimitError::ZeroLimit)
    }
    fn context_tokens(&self) -> Option<u64> {
        Some(self.context_tokens.load(Ordering::SeqCst))
    }
    fn compatible_output_is_server_bounded(&self) -> bool {
        self.server_bounded.load(Ordering::SeqCst)
    }
    fn image_input_supported(&self) -> bool {
        self.image_capable.load(Ordering::SeqCst)
    }

    fn protocol_family(&self) -> ProtocolFamily {
        self.family
    }

    fn issue(&self) -> Result<ResolvedModelTarget, TargetError> {
        self.issued.fetch_add(1, Ordering::SeqCst);
        let provider = self.provider.clone();
        let model = self.model.clone();
        let account = AccountId::new("acct_product")
            .ok_or_else(|| TargetError::Fixture("account identity was refused".to_owned()))?;
        let credential_version = CredentialVersion::new("v1")
            .ok_or_else(|| TargetError::Fixture("credential version was refused".to_owned()))?;
        let policy = PolicyVersion::new("policy_product")
            .ok_or_else(|| TargetError::Fixture("policy identity was refused".to_owned()))?;
        self.registry
            .issue(
                &provider,
                &model,
                None,
                RoutingRequest {
                    route: self.route.clone(),
                    account,
                    credential_version,
                    policy,
                },
            )
            .map_err(|error| TargetError::Fixture(format!("target issuance refused: {error:?}")))
    }
}

fn targets(family: ProtocolFamily) -> Result<Arc<CountingTargets>, String> {
    targets_for(family, "openai", "gpt-5-codex")
}

fn targets_for(
    family: ProtocolFamily,
    provider_id: &str,
    model_id: &str,
) -> Result<Arc<CountingTargets>, String> {
    let provider =
        ProviderId::new(provider_id).ok_or_else(|| "provider identity was refused".to_owned())?;
    let model = ModelId::new(model_id).ok_or_else(|| "model identity was refused".to_owned())?;
    let base =
        BaseModelId::new(model_id).ok_or_else(|| "base-model identity was refused".to_owned())?;
    let model_family = ModelFamilyId::new(provider_id)
        .ok_or_else(|| "model-family identity was refused".to_owned())?;
    let version = ModelCatalogVersion::new("real-model-headless-test")
        .ok_or_else(|| "catalog version was refused".to_owned())?;
    let catalog = ModelCatalog::load(
        version,
        vec![ModelCatalogRecord::new(
            provider.clone(),
            model.clone(),
            base,
            model_family,
            None,
        )],
    )
    .ok_or_else(|| "catalog was refused".to_owned())?;
    let route = ModelRouteId::new("route_product")
        .ok_or_else(|| "route identity was refused".to_owned())?;
    Ok(Arc::new(CountingTargets {
        family,
        provider,
        model,
        route,
        registry: ModelRegistry::install(catalog),
        issued: AtomicUsize::new(0),
        context_tokens: std::sync::atomic::AtomicU64::new(128_000),
        output_limit: std::sync::atomic::AtomicU32::new(32_000),
        server_bounded: std::sync::atomic::AtomicBool::new(false),
        image_capable: std::sync::atomic::AtomicBool::new(false),
    }))
}

fn cache_key(label: &str) -> Result<PromptCacheKey, String> {
    let session = format!("ses_cache_{label}")
        .parse::<SessionId>()
        .map_err(|error| error.to_string())?;
    PromptCacheKey::for_session(&session).map_err(|error| error.to_string())
}

/// Whether a request planned after `earlier` unanswered inputs asks to
/// compact when its automatic limit sits at its own raw estimate, and when
/// it sits at the size admission judges it at: the reducible history at its
/// own size beside the rest of the request on the densest bound.
fn compacts_at_raw_and_judged_ceiling(
    label: &str,
    earlier: &[&str],
) -> Result<(bool, bool), String> {
    let concrete = targets(ProtocolFamily::ChatGptCodex)?;
    let first = concrete.issue().map_err(|error| error.to_string())?;
    let step = StepNumber::new(1).ok_or("step")?;
    let (continuation, _scratch) =
        DurableContinuation::with_prompts_for_test(label, earlier, "hello")?;
    let mut plan = ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::ChatGptCodex,
            first_target: Some(first),
            targets: concrete,
        },
        "hello".into(),
        cache_key(label)?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation,
        step,
    );
    let planned = plan
        .plan(step, 1, HistoryGeneration::new(1))
        .map_err(|error| error.detail)?;
    let raw = crate::continuation::admission::estimate(&planned.request)
        .map_err(|error| format!("estimate failed: {error:?}"))?;
    let charged = plan.admission.byte_charged.unwrap_or_default();
    let reducible = charged.units.min(raw);
    let judged = crate::continuation::admission::densest_beside(
        &planned.request,
        raw - reducible,
        charged.images,
    ) + reducible;
    let mut compacts = |ceiling| {
        plan.admission.compaction.model_auto_compact_token_limit = Some(ceiling);
        match plan.context_admission(&planned) {
            Ok(None) => Ok(false),
            Ok(Some(grapt_types::CompactionTrigger::PolicyThreshold)) => Ok(true),
            other => Err(format!("unexpected admission {other:?}")),
        }
    };
    Ok((compacts(raw)?, compacts(judged)?))
}

/// A first turn with nothing to compact is judged by one size at both the
/// automatic ceiling and the window, so the ceiling cannot refuse what the
/// window admits. Earlier unanswered inputs are compactable, and here the
/// instructions and tools fit the window alone, so a request after them is
/// held to the byte bound at both. Only an envelope that alone fills a small
/// window holds just the compactable history to it, so a model that reports
/// no usage is not locked out once its first answer becomes history.
#[test]
fn a_bare_first_turn_meets_the_ceiling_at_its_densest_size() -> Result<(), String> {
    let (bare_raw, _) = compacts_at_raw_and_judged_ceiling("bare_ceiling", &[])?;
    assert!(!bare_raw);
    let (earlier_raw, earlier_judged) = compacts_at_raw_and_judged_ceiling(
        "earlier_ceiling",
        &["an earlier request that was never answered"],
    )?;
    assert!(earlier_raw);
    assert!(earlier_judged);
    Ok(())
}

#[test]
fn swr_c5_h1_description_bytes_drive_exact_product_admission_boundary() -> Result<(), String> {
    let concrete = targets(ProtocolFamily::ChatGptCodex)?;
    let first = concrete.issue().map_err(|error| error.to_string())?;
    let step = StepNumber::new(1).ok_or("step")?;
    let (continuation, _scratch) = DurableContinuation::empty_for_test("swr-diagnosis")?;
    let diagnosis = crate::continuation::admission::DiagnosisSlot::default();
    let mut published = grapt_extensions::mcp::PublishedTools::default();
    published.definitions.push(grapt_provider::ToolDefinition {
        input_format: grapt_provider::ToolInputFormat::Json,
        name: "described_tool".into(),
        description: Some("d".repeat(512)),
        input_schema: "{}".into(),
    });
    let mut plan = ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::ChatGptCodex,
            first_target: Some(first),
            targets: concrete.clone(),
        },
        "hello".into(),
        cache_key("swr_diagnosis")?,
        Arc::new(published),
        continuation,
        step,
    )
    .with_admission_diagnosis(diagnosis.clone());
    let planned = plan
        .plan(step, 1, HistoryGeneration::new(1))
        .map_err(|error| error.detail)?;
    // A request with history behind it can be compacted, so the
    // uncalibrated byte bound holds it to the exact boundary.
    plan.admission.compactable_items = 1;
    plan.admission.byte_charged = None;
    assert_eq!(plan.context_admission(&planned), Ok(None));
    let recorded = diagnosis
        .matching(grapt_types::CompactionTrigger::ContextOverflow)
        .ok_or("actual admission estimate was not retained")?;
    assert_eq!(
        recorded.estimate_basis,
        crate::continuation::admission::EstimateBasis::Estimated
    );
    assert!(recorded.estimate > 0);
    assert_eq!(recorded.budget, 128_000);
    assert_eq!(
        recorded.trigger,
        grapt_types::CompactionTrigger::ContextOverflow
    );
    let mut omitted = planned.request.clone();
    let ProviderRequest::ChatGptCodex(omitted_request) = &mut omitted else {
        return Err("description admission changed provider family".into());
    };
    omitted_request
        .tools
        .iter_mut()
        .find(|tool| tool.name == "described_tool")
        .ok_or("described tool missing")?
        .description = None;
    let omitted = crate::continuation::admission::estimate(&omitted)
        .map_err(|error| format!("omitted estimate failed: {error:?}"))?;
    assert_eq!(
        recorded.estimate.checked_sub(omitted),
        Some(512),
        "description bytes escaped conservative admission"
    );
    let threshold = smallest_fitting_window(&planned.request, recorded.estimate);
    concrete.context_tokens.store(threshold, Ordering::SeqCst);
    assert_eq!(plan.context_admission(&planned), Ok(None));
    concrete
        .context_tokens
        .store(threshold - 1, Ordering::SeqCst);
    assert_eq!(
        plan.context_admission(&planned),
        Ok(Some(grapt_types::CompactionTrigger::PolicyThreshold))
    );
    Ok(())
}

#[test]
fn window_floor_discards_pending_annotations_even_on_admission() -> Result<(), String> {
    let (mut plan, _scratch) =
        ceiling_test_plan(ProtocolFamily::OpenAiResponses, "floor", 120_000, 4096)?;
    let planned = plan
        .plan(
            StepNumber::new(1).ok_or("step")?,
            1,
            HistoryGeneration::new(1),
        )
        .map_err(|e| e.detail)?;
    let floor = grapt_types::EventSeq::new(1);
    plan.admission.window_floor = Some(floor);
    plan.prompt_context.pending = Some((
        floor,
        grapt_session::notice::turn_context::TurnDelta {
            session_start: Some("already anchored before floor".into()),
            ..Default::default()
        },
    ));
    // This plan has no instruction owner, so a durable write would fail.
    assert_eq!(plan.context_admission(&planned), Ok(None));
    assert!(plan.prompt_context.pending.is_none());
    Ok(())
}

#[test]
fn prompt_cache_freezes_new_warnings_between_tool_steps() {
    let mut context = InstructionContext::new();
    let warning = [grapt_provider::CodexInputItem::Message(
        grapt_provider::InputMessage {
            role: grapt_provider::MessageRole::System,
            content: "AGENTS.md changed".into(),
        },
    )];
    assert!(context.standing_notices(&[]).is_empty());
    assert!(context.standing_notices(&warning).is_empty());
    context.promoted();
    assert_eq!(context.standing_notices(&warning), warning);
}

fn ceiling_test_plan(
    family: ProtocolFamily,
    label: &str,
    window: u64,
    output_limit: u32,
) -> Result<(ProductPlan, crate::continuation::TestContinuationScratch), String> {
    let concrete = targets(family)?;
    concrete.context_tokens.store(window, Ordering::SeqCst);
    concrete.output_limit.store(output_limit, Ordering::SeqCst);
    let step = StepNumber::new(1).ok_or("Step")?;
    let (continuation, scratch) = DurableContinuation::with_prompt_for_test(label, "hello")?;
    let route = crate::production::PlanRoute {
        family,
        first_target: Some(concrete.issue().map_err(|e| e.to_string())?),
        targets: concrete,
    };
    let tools = Arc::new(grapt_extensions::mcp::PublishedTools::default());
    Ok((
        ProductPlan::new(
            route,
            "hello".into(),
            cache_key(label)?,
            tools,
            continuation,
            step,
        ),
        scratch,
    ))
}

#[test]
fn output_bounds_follow_the_model_ceiling_up_to_a_quarter_window() -> Result<(), String> {
    use ProtocolFamily::{
        BedrockConverse, GoogleGemini, OpenAiResponses, VertexGemini, WatsonxChat,
    };
    let step = StepNumber::new(1).ok_or("Step")?;
    // A zero ceiling is one the catalog does not usably state.
    for (family, window, limit, expected) in [
        (GoogleGemini, 1_000_000, 65_536, Some(65_536)),
        (GoogleGemini, 131_072, 65_536, Some(32_768)),
        (VertexGemini, 1_000_000, 65_536, Some(65_536)),
        (GoogleGemini, 32_768, 65_536, Some(8_192)),
        (GoogleGemini, 16_384, 65_536, Some(4_096)),
        (OpenAiResponses, 1_050_000, 128_000, Some(128_000)),
        (OpenAiResponses, 400_000, 128_000, Some(100_000)),
        (OpenAiResponses, 128_000, 4_096, Some(4_096)),
        (OpenAiResponses, 32_000, 128_000, Some(8_000)),
        (OpenAiResponses, 400_000, 0, Some(16_384)),
        (OpenAiResponses, 32_000, 0, Some(8_000)),
        (BedrockConverse, 1_000_000, 64_000, Some(64_000)),
        (BedrockConverse, 200_000, 64_000, Some(50_000)),
        (BedrockConverse, 32_000, 64_000, Some(8_000)),
        (BedrockConverse, 200_000, 0, None),
        (WatsonxChat, 131_072, 131_072, Some(32_768)),
        (WatsonxChat, 131_072, 4_096, Some(4_096)),
        (WatsonxChat, 32_000, 131_072, Some(8_000)),
        (WatsonxChat, 131_072, 0, Some(16_384)),
    ] {
        let case = format!("{family:?} window={window} limit={limit}");
        let (mut plan, _s) = ceiling_test_plan(family, "output_ceiling", window, limit)?;
        let planned = plan.plan(step, 1, HistoryGeneration::new(1));
        let Some(expected) = expected else {
            assert!(planned.is_err(), "{case}");
            continue;
        };
        let request = planned.map_err(|e| e.detail)?.request;
        let bound = match &request {
            ProviderRequest::GoogleGemini(r) | ProviderRequest::VertexGemini(r) => r.max_tokens,
            ProviderRequest::OpenAiResponses(r) => r.max_output_tokens,
            ProviderRequest::BedrockConverse(r) => Some(r.max_tokens),
            ProviderRequest::WatsonxChat(r) => r.max_tokens,
            _ => return Err(format!("{case} changed family")),
        };
        assert_eq!(bound.map(|b| b.value()), Some(expected), "{case}");
        // Admission reserves the whole bound and leaves the rest for input.
        let reserve = crate::continuation::admission::output_reserve(&request, window);
        assert_eq!(reserve, expected, "{case}");
        assert!(u64::from(reserve) <= window / 4, "{case}");
    }
    for (l, w, fb, want) in [
        (Some(8_192), Some(1_000_000), 16_384, 8_192),
        (Some(65_536), Some(0), 16_384, 16_384),
        (None, Some(1_000_000), 16_384, 16_384),
        (Some(0), Some(1_000_000), 16_384, 16_384),
        (Some(65_536), None, 16_384, 16_384),
        (Some(4_096), None, 16_384, 4_096),
    ] {
        assert_eq!(
            coding_request::provider_request::catalog_generation_bound(l, w, fb),
            want
        );
    }
    Ok(())
}

#[test]
fn reasoning_only_cue_reaches_the_next_request_then_is_consumed() -> Result<(), String> {
    let step = StepNumber::new(1).ok_or("Step")?;
    let (mut plan, _s) = ceiling_test_plan(
        ProtocolFamily::GoogleGemini,
        "reasoning_only_cue",
        128_000,
        32_000,
    )?;
    assert!(plan.output_continuation(grapt_runtime::OutputContinuation::ReasoningOnly));
    let p1 = plan
        .plan(step, 1, HistoryGeneration::new(1))
        .map_err(|e| e.detail)?;
    let ProviderRequest::GoogleGemini(r1) = &p1.request else {
        return Err("family".into());
    };
    assert!(r1.messages.iter().any(|i| matches!(i, grapt_provider::CodexInputItem::Message(m) if m.content.contains("only private reasoning") && m.content.contains("one small concrete step"))));
    assert!(plan.output_continuation(grapt_runtime::OutputContinuation::Disabled));
    let p2 = plan
        .plan(step, 2, HistoryGeneration::new(1))
        .map_err(|e| e.detail)?;
    let ProviderRequest::GoogleGemini(r2) = &p2.request else {
        return Err("family".into());
    };
    assert!(!r2.messages.iter().any(|i| matches!(i, grapt_provider::CodexInputItem::Message(m) if m.content.contains("output limit recovery"))));
    Ok(())
}

#[test]
fn first_attempt_consumes_preissued_target_and_retry_issues_fresh() -> Result<(), String> {
    for family in [
        ProtocolFamily::OpenAiResponses,
        ProtocolFamily::ChatGptCodex,
        ProtocolFamily::AnthropicMessages,
        ProtocolFamily::OpenAiCompatible,
    ] {
        let mut previous_tools = None;
        for prompt in ["hello", "later request"] {
            assert_requests_for_family(family, prompt, &mut previous_tools)?;
        }
    }
    Ok(())
}

fn assert_requests_for_family(
    family: ProtocolFamily,
    prompt: &str,
    previous_tools: &mut Option<Vec<grapt_provider::ToolDefinition>>,
) -> Result<(), String> {
    let concrete = targets(family)?;
    let first = concrete.issue().map_err(|error| error.to_string())?;
    let step = StepNumber::new(1).ok_or("Step")?;
    let (continuation, _scratch) =
        DurableContinuation::with_prompt_for_test("pc-families", prompt)?;
    let key = cache_key("pc_family")?;
    let mut plan = ProductPlan::new(
        crate::production::PlanRoute {
            family,
            first_target: Some(first),
            targets: concrete.clone(),
        },
        prompt.into(),
        key.clone(),
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation,
        step,
    )
    .with_web_search(Some(grapt_provider::WebSearchSpec::new(
        grapt_provider::WebSearchAccess::Cached,
    )))
    .with_shell_description("Available shells: fixture-shell-list.".into());
    let search = ToolName::new("web_search".to_owned()).ok_or("tool name")?;
    let supports_search = matches!(
        family,
        ProtocolFamily::ChatGptCodex | ProtocolFamily::OpenAiResponses
    );
    for ordinal in 1..=2 {
        let planned = plan
            .plan(step, ordinal, HistoryGeneration::new(1))
            .map_err(|error| error.detail)?;
        assert_eq!(planned.request.family(), family);
        assert_eq!(
            planned.request.model(),
            planned.authority.model().model_ref()
        );
        assert_eq!(planned.request.model().model().as_str(), "gpt-5-codex");
        assert_eq!(planned.request.model().provider().as_str(), "openai");
        assert_patch_catalog(&planned, previous_tools)?;
        assert_eq!(planned.request.web_search().is_some(), supports_search);
        assert_eq!(planned.authority.tool_is_visible(&search), supports_search);
        assert!(!planned
            .request
            .tools()
            .iter()
            .any(|tool| tool.name == search.as_str()));
        let input = match &planned.request {
            ProviderRequest::OpenAiResponses(request) => &request.input,
            ProviderRequest::ChatGptCodex(request) => {
                assert_eq!(
                    request.prompt_cache_key.as_ref(),
                    Some(&key),
                    "the initial attempt lost its Session-stable provider cache coordinate"
                );
                &request.input
            }
            ProviderRequest::AnthropicMessages(request) => {
                assert_eq!(
                    request.max_tokens.value(),
                    concrete
                        .anthropic_max_tokens()
                        .map_err(|error| error.to_string())?
                        .value()
                );
                assert_eq!(
                    request.prompt_cache,
                    grapt_provider::AnthropicPromptCache::StablePrefix {
                        conversation: grapt_types::PromptCacheTtl::OneHour,
                    }
                );
                &request.messages
            }
            ProviderRequest::OpenAiCompatible(request) => {
                let expected = if ordinal == 1 { 16_384 } else { 32_000 };
                assert_eq!(
                    request.max_tokens.map(|bound| bound.value()),
                    Some(expected)
                );
                concrete.server_bounded.store(true, Ordering::SeqCst);
                &request.messages
            }
            _ => return Err("fixture changed its protocol family".into()),
        };
        assert!(
            matches!(input.last(), Some(grapt_provider::CodexInputItem::Message(message)) if message.content == prompt)
        );
        assert_eq!(
            concrete.issued.load(Ordering::SeqCst),
            ordinal as usize,
            "the preissued first target was not consumed exactly once or the retry was not fresh"
        );
        if family == ProtocolFamily::AnthropicMessages && ordinal == 2 {
            assert_anthropic_reserve(&mut plan, &planned, &concrete);
        }
    }
    Ok(())
}

fn assert_patch_catalog(
    planned: &grapt_runtime::PlannedAttempt,
    previous: &mut Option<Vec<grapt_provider::ToolDefinition>>,
) -> Result<(), String> {
    let tools = planned.request.tools();
    assert_eq!(
        tools
            .iter()
            .find(|tool| tool.name == "exec_command")
            .and_then(|tool| tool.description.as_deref()),
        Some("Available shells: fixture-shell-list.")
    );
    use grapt_provider::ToolInputFormat;
    let (offered, withheld) = ("apply_patch", "patch");
    let patch = tools.iter().find(|t| t.name == offered).ok_or("patch")?;
    let native = matches!(
        planned.request.family(),
        ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex
    );
    let text = matches!(patch.input_format, ToolInputFormat::Text { .. });
    assert_eq!(text, native);
    if !native {
        let description = patch.description.as_deref().ok_or("missing instructions")?;
        assert!(description.contains("input field") && !description.contains("FREEFORM"));
    }
    assert_eq!(tools.iter().filter(|tool| tool.name == offered).count(), 1);
    assert!(!tools.iter().any(|tool| tool.name == withheld));
    for (name, visible) in [(offered, true), (withheld, false)] {
        assert!(crate::tools::definitions()
            .iter()
            .any(|tool| tool.name == name));
        let name = ToolName::new(name.to_owned()).ok_or("patch tool")?;
        assert_eq!(planned.authority.tool_is_visible(&name), visible);
    }
    if let Some(previous) = previous.as_ref() {
        assert_eq!(tools, previous);
    }
    *previous = Some(tools.to_vec());
    Ok(())
}

fn assert_anthropic_reserve(
    plan: &mut ProductPlan,
    attempt: &grapt_runtime::PlannedAttempt,
    target: &CountingTargets,
) {
    use crate::continuation::admission::output_reserve;
    let reserve = u64::from(output_reserve(&attempt.request, u64::MAX));
    assert_eq!(reserve, 32_000);
    assert_eq!(plan.context_admission(attempt), Ok(None));
    target.context_tokens.store(reserve, Ordering::SeqCst);
    assert_ne!(plan.context_admission(attempt), Ok(None));
}

fn catalog_model(vendor: &str, name: &str) -> grapt_types::ModelRef {
    use grapt_types::{
        BaseModelId, ModelCatalog, ModelCatalogRecord, ModelCatalogVersion, ModelFamilyId, ModelId,
        ProviderId,
    };
    let (Some(provider), Some(model), Some(base), Some(family), Some(version)) = (
        ProviderId::new(vendor),
        ModelId::new(name),
        BaseModelId::new(name),
        ModelFamilyId::new(vendor),
        ModelCatalogVersion::new("test-catalog"),
    ) else {
        panic!("test model coordinates must be non-empty")
    };
    let record = ModelCatalogRecord::new(provider.clone(), model.clone(), base, family, None);
    let Some(catalog) = ModelCatalog::load(version, vec![record]) else {
        panic!("test catalog")
    };
    let Some(entry) = catalog.entry(&provider, &model, None) else {
        panic!("catalog entry")
    };
    grapt_types::ModelRef::from_catalog(entry)
}

#[test]
fn only_anthropic_models_get_compatible_cache_breakpoints() {
    use grapt_provider::CompatiblePromptCache::{AnthropicBreakpoints, Off};
    for (vendor, name, expected) in [
        (
            "openrouter",
            "anthropic/claude-sonnet-5.5",
            AnthropicBreakpoints,
        ),
        ("openrouter", "some-host/claude-like", AnthropicBreakpoints),
        ("anthropic", "sonnet", AnthropicBreakpoints),
        ("openrouter", "openai/gpt-6-luna", Off),
        ("xai", "grok-4", Off),
    ] {
        assert_eq!(
            super::coding_request::provider_request::compatible_prompt_cache(&catalog_model(
                vendor, name
            )),
            expected,
            "{vendor}/{name}"
        );
    }
}

/// A target and the large tool descriptions that separate the judged size
/// from the packing margin.
fn threshold_target() -> Result<
    (
        Arc<CountingTargets>,
        Arc<grapt_extensions::mcp::PublishedTools>,
        StepNumber,
    ),
    String,
> {
    let concrete = targets(ProtocolFamily::ChatGptCodex)?;
    let step = StepNumber::new(1).ok_or("step")?;
    let mut published = grapt_extensions::mcp::PublishedTools::default();
    for index in 0..10 {
        published.definitions.push(grapt_provider::ToolDefinition {
            input_format: grapt_provider::ToolInputFormat::Json,
            name: format!("described_tool_{index}"),
            description: Some("d".repeat(4096)),
            input_schema: "{}".into(),
        });
    }
    Ok((concrete, Arc::new(published), step))
}

/// A plan for a fresh Session whose earlier execution, on this exact target
/// issuance, confirmed 0.3 tokens per estimated unit. A `switched` plan runs
/// on another issuance, which has reported nothing yet.
fn calibrated_threshold_plan(
    concrete: &Arc<CountingTargets>,
    published: &Arc<grapt_extensions::mcp::PublishedTools>,
    step: StepNumber,
    label: &str,
    switched: bool,
) -> Result<
    (
        ProductPlan,
        crate::continuation::admission::Calibration,
        crate::continuation::TestContinuationScratch,
    ),
    String,
> {
    use crate::continuation::admission::{estimate, Accounting, SessionCalibrations};
    use grapt_extensions::compaction_config::CompactionSettings;
    let target = concrete.issue().map_err(|error| error.to_string())?;
    let owner: grapt_types::SessionId = format!("ses_{}", label.replace('-', "_"))
        .parse()
        .map_err(|_| "session")?;
    let sessions = SessionCalibrations::default();
    let (continuation, scratch) = DurableContinuation::empty_for_test(label)?;
    let earlier = estimate_request(published)?;
    let units = estimate(&earlier).map_err(|error| format!("{error:?}"))?;
    let mut primer = Accounting::for_session(sessions.clone(), owner.clone());
    primer
        .estimate(&earlier, &target, None)
        .map_err(|error| format!("{error:?}"))?;
    primer.admitted(&grapt_types::PhysicalAttemptId::new(label).ok_or("attempt")?);
    primer
        .estimate(&earlier, &target, Some(units * 3 / 10))
        .map_err(|error| format!("{error:?}"))?;
    let calibration = primer.calibration_for(&target).ok_or("no calibration")?;
    // Issuances of one registry are one target; another registry's is not.
    let planned = if switched {
        targets(ProtocolFamily::ChatGptCodex)?
            .issue()
            .map_err(|error| error.to_string())?
    } else {
        target
    };
    let plan = ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::ChatGptCodex,
            first_target: Some(planned),
            targets: concrete.clone(),
        },
        "hello".into(),
        cache_key("cq_threshold")?,
        published.clone(),
        continuation,
        step,
    )
    .with_session_calibration(sessions, owner)
    .with_compaction(CompactionSettings::default());
    Ok((plan, calibration, scratch))
}

/// The smallest window in which `count` input tokens fit beside `request`'s
/// reserve, which itself depends on the window.
fn smallest_fitting_window(request: &ProviderRequest, count: u64) -> u64 {
    use crate::continuation::admission::{fits, output_reserve};
    (count..)
        .find(|window| fits(count, output_reserve(request, *window), *window))
        .unwrap_or(u64::MAX)
}

/// The planned request with its judged size, packing charge and reserve.
fn judged_threshold_request(
    plan: &mut ProductPlan,
    calibration: &crate::continuation::admission::Calibration,
    step: StepNumber,
) -> Result<(grapt_runtime::PlannedAttempt, u64, u64, u64), String> {
    use crate::continuation::admission::{estimate, output_reserve};
    let planned = plan
        .plan(step, 1, HistoryGeneration::new(1))
        .map_err(|error| error.detail)?;
    let full = estimate(&planned.request).map_err(|error| format!("{error:?}"))?;
    let tokens = calibration
        .tokens(full)
        .map_err(|error| format!("{error:?}"))?;
    let packed = calibration
        .charge(full)
        .map_err(|error| format!("{error:?}"))?;
    let reserve = u64::from(output_reserve(&planned.request, u64::MAX));
    Ok((planned, tokens, packed, reserve))
}

#[test]
fn cq_the_window_is_judged_at_the_observed_ratio() -> Result<(), String> {
    use grapt_types::CompactionTrigger::PolicyThreshold;
    for switched in [false, true] {
        let (concrete, published, step) = threshold_target()?;
        let (mut plan, calibration, _scratch) =
            calibrated_threshold_plan(&concrete, &published, step, "cq-threshold", switched)?;
        let (planned, tokens, packed, _) = judged_threshold_request(&mut plan, &calibration, step)?;
        let judged = smallest_fitting_window(&planned.request, tokens);
        let packed = smallest_fitting_window(&planned.request, packed);
        let (window, switched_below) = if switched {
            // A target without usage must get a chance to send its first request.
            assert!(judged <= 32_000 && packed > 32_000);
            (32_000, true)
        } else {
            (packed - 1, false)
        };
        concrete.context_tokens.store(window, Ordering::SeqCst);
        assert_eq!(plan.context_admission(&planned), Ok(None));
        assert_eq!(plan.admission.diagnosis.policy_request_fits(), Some(true));
        concrete.context_tokens.store(judged - 1, Ordering::SeqCst);
        if switched_below {
            assert_eq!(plan.context_admission(&planned), Ok(None));
        } else {
            // With zero compactable history, a request exceeding the window at
            // its observed ratio is provably unfittable; with compactable
            // history present, it triggers policy-threshold compaction.
            assert_eq!(
                plan.context_admission(&planned),
                Err(grapt_types::ContextFailure::ContextUnfittable.into())
            );
            plan.admission.compactable_items = 1;
            assert_eq!(plan.context_admission(&planned), Ok(Some(PolicyThreshold)));
            assert_eq!(plan.admission.diagnosis.policy_request_fits(), Some(false));
        }
    }
    Ok(())
}

/// The coding request a plan with these tools builds for "hello".
fn estimate_request(
    published: &Arc<grapt_extensions::mcp::PublishedTools>,
) -> Result<ProviderRequest, String> {
    let concrete = targets(ProtocolFamily::ChatGptCodex)?;
    let step = StepNumber::new(1).ok_or("step")?;
    let (continuation, _scratch) = DurableContinuation::empty_for_test("cq-threshold-request")?;
    let mut plan = ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::ChatGptCodex,
            first_target: Some(concrete.issue().map_err(|error| error.to_string())?),
            targets: concrete,
        },
        "hello".into(),
        cache_key("cq_threshold")?,
        published.clone(),
        continuation,
        step,
    );
    Ok(plan
        .plan(step, 1, HistoryGeneration::new(1))
        .map_err(|error| error.detail)?
        .request)
}

#[test]
fn recovery_trim_sizes_a_switched_target_without_foreign_thinking() -> Result<(), String> {
    use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
    for droppable in [true, false] {
        let step = StepNumber::new(1).ok_or("Step")?;
        let (continuation, _scratch) = DurableContinuation::empty_for_test("recovery-trim")?;
        let mut plan = ProductPlan::new(
            crate::production::PlanRoute {
                family: ProtocolFamily::OpenAiCompatible,
                first_target: None,
                targets: targets(ProtocolFamily::OpenAiCompatible)?,
            },
            "hello".into(),
            cache_key("recovery_trim")?,
            Arc::new(grapt_extensions::mcp::PublishedTools::default()),
            continuation.after_no_progress_for_test()?,
            step,
        );
        let mut request = plan
            .plan(step, 1, HistoryGeneration::new(1))
            .map_err(|error| error.detail)?
            .request;
        let ProviderRequest::OpenAiCompatible(compatible) = &mut request else {
            return Err("wrong family".into());
        };
        let message =
            |role, content: String| CodexInputItem::Message(InputMessage { role, content });
        let current = compatible.messages.pop().ok_or("current input")?;
        let history_start = compatible.messages.len();
        compatible
            .messages
            .push(message(MessageRole::User, "anchor".into()));
        if droppable {
            let thinking = serde_json::json!({"kind":"anthropic-thinking-v1","thinking":"t",
                "signature":"s","binding":vec![0u8; 32]});
            let replay = grapt_provider::ProviderReplay::restore(
                ProviderId::new("anthropic").ok_or("provider")?,
                ModelId::new("claude-test").ok_or("model")?,
                None,
                &thinking.to_string(),
            )
            .map_err(|error| error.to_string())?;
            compatible.messages.extend([
                message(MessageRole::User, "old".into()),
                CodexInputItem::AssistantResponseStart,
                CodexInputItem::ProviderReplay(replay),
                message(MessageRole::Assistant, "old answer".into()),
                message(MessageRole::User, "recent".into()),
            ]);
        }
        compatible.messages.extend([
            CodexInputItem::AssistantResponseStart,
            message(MessageRole::Assistant, "r".repeat(400_000)),
        ]);
        let protected_from = compatible.messages.len();
        compatible.messages.push(current);
        let before = format!("{request:?}");
        let mut boundary = RequestBoundary {
            history_start,
            protected_from,
            turn_end: protected_from + 1,
            shortened_retained_users: std::collections::BTreeSet::new(),
            provenance: Default::default(),
            overlay: Vec::new(),
            unknown_notices: Vec::new(),
            mail: Vec::new(),
        };
        let trimmed = plan
            .trim_context(&mut request, &mut boundary)
            .map_err(|error| error.detail)?;
        if droppable {
            // Foreign thinking must be removed before sizing. The boundary
            // must still refer to the current input after that removal.
            let ProviderRequest::OpenAiCompatible(compatible) = &request else {
                return Err("wrong family".into());
            };
            assert!(!format!("{request:?}").contains("ProviderReplay"));
            assert!(matches!(compatible.messages.last(),
                Some(CodexInputItem::Message(message)) if message.content == "hello"));
            assert_eq!(boundary.protected_from, protected_from - 1);
        } else {
            // With only protected context, ordinary admission must see the
            // original request and decide on compaction.
            assert!(!trimmed);
            assert_eq!(format!("{request:?}"), before);
        }
    }
    Ok(())
}

#[test]
fn trim_request_only_refuses_unfittable_when_non_compactable_minimum_exceeds_window(
) -> Result<(), String> {
    use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
    use grapt_runtime::provider_source::PlanRefusalCause;
    let message = |role, content: String| CodexInputItem::Message(InputMessage { role, content });
    for (compactable_reply, current_prompt, expect_unfittable) in [
        // Huge text-only reply after objective is still compactable -> Ok(false).
        ("a".repeat(200_000), "short prompt".to_owned(), false),
        // Oversized current user prompt cannot be compacted -> ContextUnfittable.
        ("small reply".to_owned(), "u".repeat(200_000), true),
    ] {
        let step = StepNumber::new(1).ok_or("step")?;
        let (continuation, _scratch) = DurableContinuation::empty_for_test("trim-strict-floor")?;
        let target_auth = targets(ProtocolFamily::ChatGptCodex)?;
        target_auth.context_tokens.store(32_768, Ordering::SeqCst);
        let mut plan = ProductPlan::new(
            crate::production::PlanRoute {
                family: ProtocolFamily::ChatGptCodex,
                first_target: None,
                targets: target_auth,
            },
            "hello".into(),
            cache_key("trim_strict_floor")?,
            Arc::new(grapt_extensions::mcp::PublishedTools::default()),
            continuation.after_no_progress_for_test()?,
            step,
        );
        let mut request = plan
            .plan(step, 1, HistoryGeneration::new(1))
            .map_err(|error| error.detail)?
            .request;
        let ProviderRequest::ChatGptCodex(codex) = &mut request else {
            return Err("wrong family".into());
        };
        let _ = codex.input.pop().ok_or("current")?;
        let history_start = codex.input.len();
        codex.input.extend([
            message(MessageRole::User, "governing objective".into()),
            CodexInputItem::AssistantResponseStart,
            message(MessageRole::Assistant, compactable_reply),
        ]);
        let protected_from = codex.input.len();
        codex.input.push(message(MessageRole::User, current_prompt));
        let mut boundary = RequestBoundary {
            history_start,
            protected_from,
            turn_end: protected_from + 1,
            shortened_retained_users: std::collections::BTreeSet::new(),
            provenance: crate::context_projection::Provenance {
                retained: [history_start].into(),
                ..Default::default()
            },
            overlay: Vec::new(),
            unknown_notices: Vec::new(),
            mail: Vec::new(),
        };
        let outcome = plan.trim_context(&mut request, &mut boundary);
        if expect_unfittable {
            let refusal = outcome.err().ok_or("expected ContextUnfittable refusal")?;
            assert_eq!(refusal.cause, PlanRefusalCause::ContextUnfittable);
        } else {
            assert_eq!(outcome, Ok(false));
        }
    }
    Ok(())
}

#[test]
fn an_unavailable_selected_target_stays_typed_in_coding_plan_refusal(
) -> Result<(), Box<dyn std::error::Error>> {
    use std::error::Error;

    let family = ProtocolFamily::ChatGptCodex;
    let mut concrete = targets(family)?;
    Arc::get_mut(&mut concrete)
        .ok_or("target fixture has multiple owners")?
        .registry
        .supersede(
            ModelCatalogVersion::new("replacement-catalog").ok_or("replacement version")?,
            vec![ModelCatalogRecord::new(
                ProviderId::new("openai").ok_or("provider")?,
                ModelId::new("replacement").ok_or("replacement model")?,
                BaseModelId::new("replacement").ok_or("replacement base")?,
                ModelFamilyId::new("openai").ok_or("family")?,
                None,
            )],
        )
        .ok_or("replacement catalog was refused")?;
    let step = StepNumber::new(1).ok_or("Step number")?;
    let (continuation, _scratch) = DurableContinuation::empty_for_test("target-source")?;
    let mut plan = ProductPlan::new(
        crate::production::PlanRoute {
            family,
            first_target: None,
            targets: concrete,
        },
        "hello".into(),
        cache_key("target_source")?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation,
        step,
    );
    let refusal = plan
        .coding_request(step, Ok(None))
        .err()
        .ok_or("coding plan issued a target absent from the registry")?;
    let source = refusal
        .source()
        .and_then(|cause| cause.downcast_ref::<TargetError>())
        .ok_or("target cause was lost")?;
    assert!(matches!(source, TargetError::Fixture(_)));
    assert_eq!(refusal.to_string(), source.to_string());
    Ok(())
}

#[test]
fn plan_mode_and_inspect_never_offer_live_or_cached_provider_web_search() -> Result<(), String> {
    use grapt_permission::preset::{Preset, ShellContainment};
    use grapt_provider::{WebSearchAccess, WebSearchSpec};
    use grapt_types::SessionMode;

    let plan_for = |policy: crate::permission_preset::ResolvedPolicy,
                    access: WebSearchAccess|
     -> Result<Option<WebSearchSpec>, String> {
        let concrete = targets(ProtocolFamily::OpenAiResponses)?;
        let first = concrete.issue().map_err(|error| error.to_string())?;
        let step = StepNumber::new(1).ok_or("Step")?;
        let (continuation, _scratch) =
            DurableContinuation::with_prompt_for_test("ws-policy", "inspect code")?;
        let mut plan = ProductPlan::new(
            crate::production::PlanRoute {
                family: ProtocolFamily::OpenAiResponses,
                first_target: Some(first),
                targets: concrete,
            },
            "inspect code".into(),
            cache_key("ws_policy")?,
            Arc::new(grapt_extensions::mcp::PublishedTools::default()),
            continuation,
            step,
        )
        .with_web_search(Some(WebSearchSpec::new(access)))
        .with_policy(policy);
        let planned = plan
            .plan(step, 1, HistoryGeneration::new(1))
            .map_err(|error| error.detail)?;
        Ok(planned.request.web_search().cloned())
    };

    for access in [WebSearchAccess::Live, WebSearchAccess::Cached] {
        // /plan denies provider web_search even under Bypass.
        for preset in Preset::ALL {
            let policy = crate::permission_preset::ResolvedPolicy::for_test(
                preset,
                SessionMode::Plan,
                ShellContainment::Contained,
            );
            assert!(
                plan_for(policy, access)?.is_none(),
                "/plan offered {access:?} web_search under {}",
                preset.name()
            );
        }
        // Inspect denies provider web_search in implement mode too.
        let inspect = crate::permission_preset::ResolvedPolicy::for_test(
            Preset::Inspect,
            SessionMode::Implement,
            ShellContainment::Contained,
        );
        assert!(
            plan_for(inspect, access)?.is_none(),
            "Inspect offered {access:?} web_search"
        );
    }

    // Maintainer does not silently offer Live server-side web_search without explicit allow.
    let maintainer = crate::permission_preset::ResolvedPolicy::for_test(
        Preset::Maintainer,
        SessionMode::Implement,
        ShellContainment::Contained,
    );
    assert!(plan_for(maintainer, WebSearchAccess::Live)?.is_none());

    // Explicit user permission `websearch: allow` (or Bypass in Implement) permits Live search.
    let doc = grapt_extensions::CatalogDocument {
        directory: "/repo".into(),
        source: "/home/user/grapt.json".into(),
        origin: grapt_plugin::PluginOrigin::UserGlobal,
        value: grapt_config::decode(
            br#"{"permission":{"websearch":"allow"}}"#,
            grapt_extensions::bounds().map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?
        .into_value(),
    };
    let explicit = crate::permission_preset::ResolvedPolicy::for_test_with_documents(
        Preset::Maintainer,
        SessionMode::Implement,
        &[doc],
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(
        plan_for(explicit, WebSearchAccess::Live)?.map(|s| s.access()),
        Some(WebSearchAccess::Live)
    );
    Ok(())
}

/// A plan, its request and boundary, and the scratch its store lives in.
type RestartRecoveryRequest = (
    ProductPlan,
    ProviderRequest,
    RequestBoundary,
    crate::continuation::TestContinuationScratch,
);

/// A planned `family` request whose history is the task, then an opaque
/// provider compaction (Responses) or an oversized summary (otherwise), then
/// the current input, all well inside the 128K window.
fn restart_recovery_request(family: ProtocolFamily) -> Result<RestartRecoveryRequest, String> {
    recovery_request(family, |continuation| continuation)
}

/// [`restart_recovery_request`] on a continuation `prepare` returns.
fn recovery_request(
    family: ProtocolFamily,
    prepare: impl FnOnce(DurableContinuation) -> DurableContinuation,
) -> Result<RestartRecoveryRequest, String> {
    use crate::continuation::admission::input_mut;
    use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
    let message = |role, content: String| CodexInputItem::Message(InputMessage { role, content });
    let step = StepNumber::new(1).ok_or("Step")?;
    let (continuation, scratch) = DurableContinuation::empty_for_test("restart-recovery")?;
    let continuation = prepare(continuation);
    let concrete = targets(family)?;
    let model = concrete
        .issue()
        .map_err(|error| error.to_string())?
        .model_ref()
        .clone();
    let mut plan = ProductPlan::new(
        crate::production::PlanRoute {
            family,
            first_target: None,
            targets: concrete,
        },
        "hello".into(),
        cache_key("restart_recovery")?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation,
        step,
    );
    let mut request = plan
        .plan(step, 1, HistoryGeneration::new(1))
        .map_err(|error| error.detail)?
        .request;
    let rows = input_mut(&mut request);
    let current = rows.pop().ok_or("current input")?;
    let history_start = rows.len();
    rows.push(message(MessageRole::User, "the task".into()));
    if family == ProtocolFamily::OpenAiResponses {
        let state = serde_json::json!({"kind": "openai-compaction-v1", "binding": vec![0u8; 32],
            "item": {"type": "compaction", "id": "cmp_restart", "encrypted_content": "c".repeat(20_000)}});
        let replay = grapt_provider::ProviderReplay::restore(
            model.provider().clone(),
            model.model().clone(),
            model.variant().cloned(),
            &state.to_string(),
        )
        .map_err(|error| error.to_string())?;
        rows.push(CodexInputItem::ProviderReplay(replay));
    } else {
        let summary = grapt_engine::continuation::retained_users::SUMMARY_LABEL;
        rows.push(message(
            MessageRole::Assistant,
            format!("{summary}{}", "s".repeat(20_000)),
        ));
    }
    let protected_from = rows.len();
    rows.push(current);
    let boundary = RequestBoundary {
        history_start,
        protected_from,
        turn_end: protected_from + 1,
        shortened_retained_users: std::collections::BTreeSet::new(),
        provenance: Default::default(),
        overlay: Vec::new(),
        unknown_notices: Vec::new(),
        mail: Vec::new(),
    };
    Ok((plan, request, boundary, scratch))
}

/// After a restart a size failure owes the next input a trimmed retry whose
/// bound nothing in memory names. A request that fits the advertised window
/// still comes out strictly smaller: on Responses its opaque provider
/// compaction gives way to a notice, on Chat Completions its oversized
/// summary is shortened, and the task and current input stay exact. Without
/// that recovery the same request fits and goes out unchanged.
#[test]
fn restart_size_recovery_shrinks_a_request_that_fits_the_window() -> Result<(), String> {
    use crate::continuation::admission::input;
    use grapt_provider::CodexInputItem;
    for (family, unmeasured) in [
        (ProtocolFamily::OpenAiResponses, true),
        (ProtocolFamily::OpenAiCompatible, true),
        (ProtocolFamily::OpenAiResponses, false),
        (ProtocolFamily::OpenAiCompatible, false),
    ] {
        let (mut plan, mut request, mut boundary, _scratch) = restart_recovery_request(family)?;
        let before = format!("{request:?}");
        plan.admission.durable_trim_recovery = true;
        plan.admission.unmeasured_size_recovery = unmeasured;
        let trimmed = plan
            .trim_context(&mut request, &mut boundary)
            .map_err(|error| error.detail)?;
        assert_eq!(trimmed, unmeasured, "{family:?}");
        // What the projection discarded is no longer charged: a unit per byte
        // of text, or an opaque compaction's own density.
        let responses = family == ProtocolFamily::OpenAiResponses;
        let whole = if responses { 3_750 } else { 20_000 };
        let charged = plan.admission.byte_charged.ok_or("uncharged")?.units;
        assert_eq!(charged < whole, unmeasured, "{family:?} charged {charged}");
        if !unmeasured {
            assert_eq!(format!("{request:?}"), before, "{family:?}");
            continue;
        }
        let rows = input(&request);
        let has = |needle: &str| {
            rows.iter().any(
                |item| matches!(item, CodexInputItem::Message(message) if message.content.contains(needle)),
            )
        };
        if responses {
            assert!(!rows
                .iter()
                .any(|item| matches!(item, CodexInputItem::ProviderReplay(_))));
            assert!(has("provider compacted is omitted"));
        } else {
            assert!(has("Summary shortened to fit"));
            assert!(!has(&"s".repeat(20_000)));
        }
        for kept in ["the task", "hello"] {
            assert!(
                rows.iter().any(
                    |item| matches!(item, CodexInputItem::Message(message) if message.content == kept)
                ),
                "{family:?} lost {kept}"
            );
        }
    }
    Ok(())
}

/// The request a plan records keeps what send added beyond its durable
/// conversation (here the background recovery notice), so the request a
/// compaction leaves is measured with it: an opaque history rebuilds to a
/// body at least that notice larger than the bare history alone.
#[test]
fn a_recorded_request_keeps_what_send_adds_for_its_compaction() -> Result<(), String> {
    use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
    let step = StepNumber::new(1).ok_or("Step")?;
    let (continuation, _scratch) = DurableContinuation::empty_for_test("overlay-background")?;
    let notice = format!("[Background work recovered] {}", "b".repeat(12_000));
    let concrete = targets(ProtocolFamily::ChatGptCodex)?;
    let mut plan = ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::ChatGptCodex,
            first_target: Some(concrete.issue().map_err(|error| error.to_string())?),
            targets: concrete,
        },
        "hello".into(),
        cache_key("overlay_background")?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation.with_background_recovery(Some(notice.clone())),
        step,
    );
    plan.plan(step, 1, HistoryGeneration::new(1))
        .map_err(|error| error.detail)?;
    let diagnosis = plan.admission.diagnosis.clone();
    let opaque = vec![
        CodexInputItem::Message(InputMessage {
            role: MessageRole::Assistant,
            content: "o".repeat(20_000),
        }),
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: "hello".into(),
        }),
    ];
    let full = diagnosis
        .rebuilt_wire_bytes(&opaque)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("no recorded request")?;
    diagnosis.record_overlay(Vec::new(), Vec::new());
    let bare = diagnosis
        .rebuilt_wire_bytes(&opaque)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("no recorded request")?;
    assert!(
        full >= bare + 12_000,
        "the background notice was not carried: {full} vs {bare}"
    );
    Ok(())
}

/// A plan on a continuation that keeps compaction recovery in `registry`.
fn recovering_plan(
    registry: &crate::continuation::compaction_recovery::Registry,
    label: &str,
) -> Result<(ProductPlan, crate::continuation::TestContinuationScratch), String> {
    let step = StepNumber::new(1).ok_or("Step")?;
    let (continuation, scratch) = DurableContinuation::empty_for_test(label)?;
    let concrete = targets(ProtocolFamily::ChatGptCodex)?;
    let mut plan = ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::ChatGptCodex,
            first_target: Some(concrete.issue().map_err(|error| error.to_string())?),
            targets: concrete,
        },
        "hello".into(),
        cache_key(label)?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation.with_compaction_recovery(registry.clone()),
        step,
    );
    plan.plan(step, 1, HistoryGeneration::new(1))
        .map_err(|error| error.detail)?;
    Ok((plan, scratch))
}

/// A second overflow ends the chain on the body size its target refused,
/// which no compaction follows. That smaller limit alone owes the next
/// request a trim: the same compacted context, which fits the window, comes
/// out below the limit instead of being resent. The trimmed request stands
/// for no history, but still sizes the cold summary a further overflow
/// needs, so that summary finds an admission snapshot to be judged against.
#[test]
fn a_recorded_body_limit_trims_the_next_request_and_still_sizes_a_rebuild() -> Result<(), String> {
    use crate::continuation::admission::input;
    for family in [
        ProtocolFamily::OpenAiResponses,
        ProtocolFamily::OpenAiCompatible,
    ] {
        let registry = crate::continuation::compaction_recovery::Registry::default();
        let (mut plan, mut request, mut boundary, _scratch) =
            recovery_request(family, |continuation| {
                continuation.with_compaction_recovery(registry.clone())
            })?;
        let encoding = plan.request_encoding();
        let before = encoding
            .estimate(&request)
            .map_err(|error| error.to_string())?;
        let limit = before - 10_000;
        let PlanContext::Durable(continuation) = &plan.context else {
            return Err("durable plan".into());
        };
        continuation.body_refused(limit);
        // The next plan reads the limit; its own small request stays whole.
        let step = StepNumber::new(1).ok_or("Step")?;
        plan.plan(step, 2, HistoryGeneration::new(1))
            .map_err(|error| error.detail)?;
        // Until a body is accepted under it, the trim aims below the limit.
        assert!(
            plan.admission
                .body_limit
                .is_some_and(|target| target <= limit),
            "{family:?}"
        );
        let PlanContext::Durable(continuation) = &plan.context else {
            return Err("durable plan".into());
        };
        assert_eq!(continuation.body_limit(), Some(limit), "{family:?}");
        assert!(plan.trim_requested(), "{family:?}");
        let current = input(&request).last().cloned().ok_or("current input")?;
        let context = plan
            .finalize_context(&mut request, &mut boundary, None)
            .map_err(|error| error.detail)?;
        assert!(context.is_none(), "{family:?}: not trimmed");
        let after = encoding
            .estimate(&request)
            .map_err(|error| error.to_string())?;
        assert!(after < limit, "{family:?}: {after} vs {limit}");
        let diagnosis = &plan.admission.diagnosis;
        // The size trim measured stands for the body as sent.
        assert_eq!(
            diagnosis.sent_wire_bytes(),
            encoding.wire_bytes(&request).ok(),
            "{family:?}"
        );
        assert!(diagnosis.coding_request().is_none(), "{family:?}");
        assert!(diagnosis.covered().is_none(), "{family:?}");
        let rebuilt = diagnosis
            .rebuilt_estimate(&[current], 128_000)
            .map_err(|error| format!("{error:?}"))?;
        assert!(rebuilt.is_some(), "{family:?}: no admission snapshot");
    }
    Ok(())
}

/// An answer clears a body limit at or below the body it answered: one the
/// provider reported usage for, or one its transport saw to its terminal
/// though the provider reports no usage, as a small model behind a gateway
/// does, also once the next plan has reset the diagnosis that answer was
/// seen in. A response whose usage names nothing, with no terminal seen,
/// confirms nothing about the body it answered.
#[test]
fn only_real_usage_at_or_above_a_body_limit_clears_it() -> Result<(), String> {
    use crate::continuation::admission::ConfirmedUsage;
    let registry = crate::continuation::compaction_recovery::Registry::default();
    let (mut plan, _scratch) = recovering_plan(&registry, "body_limit_usage")?;
    let PlanContext::Durable(continuation) = &plan.context else {
        return Err("durable plan".into());
    };
    let serving = continuation.serving_target().ok_or("serving target")?;
    continuation.body_refused(40_000);
    for (usage, cleared) in [
        (None, false),
        (
            Some(ConfirmedUsage {
                input: None,
                context: None,
            }),
            false,
        ),
        (
            Some(ConfirmedUsage {
                input: Some(9_000),
                context: None,
            }),
            true,
        ),
    ] {
        let outcome = grapt_runtime::SendOutcome::default();
        plan.admission.sent_body = Some((serving.clone(), Some(40_000), outcome));
        plan.admission.accept_sent_body(&plan.context, usage);
        let PlanContext::Durable(continuation) = &plan.context else {
            return Err("durable plan".into());
        };
        assert_eq!(continuation.body_limit().is_none(), cleared, "{usage:?}");
    }
    let PlanContext::Durable(continuation) = &plan.context else {
        return Err("durable plan".into());
    };
    continuation.body_refused(40_000);
    let answered = grapt_provider::AttemptFragment::ProviderTerminal {
        finish: grapt_provider::FinishReason::Stop,
        usage: None,
        state: grapt_provider::AdapterState::none(),
    };
    let outcome = plan.admission.diagnosis.send_outcome();
    plan.admission.sent_body = Some((serving, Some(40_000), outcome.clone()));
    outcome.observe(Some(&answered), false);
    plan.admission.begin_plan(plan.initial_step);
    plan.admission.accept_sent_body(&plan.context, None);
    let PlanContext::Durable(continuation) = &plan.context else {
        return Err("durable plan".into());
    };
    assert!(
        continuation.body_limit().is_none(),
        "an answer without usage"
    );
    Ok(())
}

pub(crate) fn checkpoint_tools(
    plan: &ProductPlan,
) -> grapt_engine::continuation::deterministic_fallback::HistoryTools {
    match &plan.context {
        PlanContext::Durable(continuation) => continuation.history_tools(),
        PlanContext::Transient(_) => Default::default(),
    }
}

/// What a compaction rebuilds names `read_history` only where the request
/// as sent offers it: the final tool list, after a context hook removed it,
/// decides, not the list the hook was shown.
#[test]
fn read_history_follows_the_tool_list_a_hook_leaves() -> Result<(), String> {
    use grapt_extensions::tool_names::READ_HISTORY_TOOL;
    for removed in [false, true] {
        let step = StepNumber::new(1).ok_or("Step")?;
        let (continuation, _scratch) = DurableContinuation::empty_for_test("hook-history")?;
        let concrete = targets(ProtocolFamily::ChatGptCodex)?;
        let mut plan = ProductPlan::new(
            crate::production::PlanRoute {
                family: ProtocolFamily::ChatGptCodex,
                first_target: Some(concrete.issue().map_err(|error| error.to_string())?),
                targets: concrete,
            },
            "hello".into(),
            cache_key("hook_history")?,
            Arc::new(grapt_extensions::mcp::PublishedTools::default()),
            continuation,
            step,
        );
        if removed {
            plan = plan.with_hook_edit(|_, tools| {
                tools.retain(|tool| !matches!(tool.name.as_str(), READ_HISTORY_TOOL | "history"))
            });
        }
        let planned = plan
            .plan(step, 1, HistoryGeneration::new(1))
            .map_err(|error| error.detail)?;
        let offered = planned
            .request
            .tools()
            .iter()
            .any(|tool| tool.name == READ_HISTORY_TOOL);
        assert_eq!(offered, !removed);
        let available = checkpoint_tools(&plan);
        assert_eq!(available.read_history, !removed);
        assert_eq!(available.history, !removed);
        assert_eq!(
            available.history,
            planned
                .request
                .tools()
                .iter()
                .any(|tool| tool.name == "history")
        );
    }
    Ok(())
}

/// A text-only target is sent a notice where an image's pixels were. The
/// request a compaction rebuilds for it is prepared the same way, so a
/// rebuilt history holding an image measures exactly as the history the
/// target would be sent, with the notice and without the pixels.
#[test]
fn a_text_only_targets_rebuilt_request_is_sized_without_pixels() -> Result<(), String> {
    use grapt_provider::{
        CodexInputItem, CodexToolText, ImageDetail, ImageMedia, InputImage, InputImages,
        InputMessage, MessageRole,
    };
    let step = StepNumber::new(1).ok_or("Step")?;
    let (continuation, _scratch) = DurableContinuation::empty_for_test("text-only-rebuild")?;
    let concrete = targets(ProtocolFamily::ChatGptCodex)?;
    assert!(
        !concrete.image_input_supported(),
        "fixture target reads images"
    );
    let mut plan = ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::ChatGptCodex,
            first_target: Some(concrete.issue().map_err(|error| error.to_string())?),
            targets: concrete,
        },
        "hello".into(),
        cache_key("text_only_rebuild")?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation,
        step,
    );
    plan.plan(step, 1, HistoryGeneration::new(1))
        .map_err(|error| error.detail)?;
    let diagnosis = plan.admission.diagnosis.clone();
    let encoded = "YWJj".repeat(20_000);
    let image = InputImage::try_new(
        ImageMedia::Png,
        encoded.clone(),
        ImageDetail::Original,
        2048,
        2048,
    )
    .map_err(|error| error.to_string())?;
    let history = vec![
        CodexInputItem::ImageUser {
            text: CodexToolText::try_new("look".into()).map_err(|error| error.to_string())?,
            images: InputImages::try_new(vec![image]).map_err(|error| error.to_string())?,
        },
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: "hello".into(),
        }),
    ];
    let mut sent = history.clone();
    image_input::normalise(&mut sent, false, false).map_err(|error| error.to_string())?;
    assert!(!matches!(sent[0], CodexInputItem::ImageUser { .. }));
    let bytes = |history: &[CodexInputItem]| -> Result<u64, String> {
        diagnosis
            .rebuilt_wire_bytes(history)
            .map_err(|error| format!("{error:?}"))?
            .ok_or_else(|| "no recorded request".to_owned())
    };
    let estimate = |history: &[CodexInputItem]| {
        diagnosis
            .rebuilt_estimate(history, 128_000)
            .map_err(|error| format!("{error:?}"))
    };
    assert_eq!(bytes(&history)?, bytes(&sent)?);
    assert!(
        bytes(&history)? < encoded.len() as u64,
        "the pixels were sized"
    );
    assert_eq!(estimate(&history)?, estimate(&sent)?);
    Ok(())
}

#[test]
fn self_hosted_compatible_bound_caps_known_windows_and_preserves_unknown() {
    use super::coding_request::provider_request::{
        self_hosted_compatible_bound, SELF_HOSTED_MAX_OUTPUT_TOKENS,
    };
    assert_eq!(
        self_hosted_compatible_bound(None, Some(1_048_576)),
        Some(SELF_HOSTED_MAX_OUTPUT_TOKENS)
    );
    assert_eq!(
        self_hosted_compatible_bound(None, Some(32_768)),
        Some(8_192)
    );
    assert_eq!(
        self_hosted_compatible_bound(Some(12_000), Some(1_048_576)),
        Some(12_000)
    );
    assert_eq!(
        self_hosted_compatible_bound(Some(65_536), Some(1_048_576)),
        Some(SELF_HOSTED_MAX_OUTPUT_TOKENS)
    );
    assert_eq!(self_hosted_compatible_bound(None, None), None);
    assert_eq!(self_hosted_compatible_bound(Some(16_384), None), None);
}

#[test]
fn self_hosted_compatible_refuses_malformed_zero_output_limit() -> Result<(), String> {
    let concrete = targets(ProtocolFamily::OpenAiCompatible)?;
    concrete.server_bounded.store(true, Ordering::SeqCst);
    concrete.context_tokens.store(128_000, Ordering::SeqCst);
    concrete.output_limit.store(0, Ordering::SeqCst);
    let step = StepNumber::new(1).ok_or("step")?;
    let (continuation, _scratch) = DurableContinuation::empty_for_test("zero-limit")?;
    let mut plan = ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::OpenAiCompatible,
            first_target: Some(concrete.issue().map_err(|error| error.to_string())?),
            targets: concrete,
        },
        "hello".into(),
        cache_key("zero_limit")?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation,
        step,
    );
    let err = plan
        .plan(step, 1, HistoryGeneration::new(1))
        .err()
        .ok_or("zero output limit must refuse instead of falling back to 32768")?;
    assert!(
        err.detail.contains("positive"),
        "expected ZeroLimit refusal detail, got: {}",
        err.detail
    );
    Ok(())
}

#[test]
fn self_hosted_compatible_allows_missing_output_limit_and_caps_by_window() -> Result<(), String> {
    struct MissingOutputLimitTargets {
        inner: Arc<CountingTargets>,
        context_tokens: Option<u64>,
    }
    impl ProductTargetAuthority for MissingOutputLimitTargets {
        fn protocol_family(&self) -> ProtocolFamily {
            ProtocolFamily::OpenAiCompatible
        }
        fn issue(&self) -> Result<ResolvedModelTarget, TargetError> {
            self.inner.issue()
        }
        fn context_tokens(&self) -> Option<u64> {
            self.context_tokens
        }
        fn compatible_output_is_server_bounded(&self) -> bool {
            true
        }
        fn model_output_limit(&self) -> Result<grapt_provider::MaxOutputTokens, OutputLimitError> {
            Err(OutputLimitError::MissingLimit)
        }
    }

    // Known 128K window with null/missing output limit caps max_tokens at window/4 = 32,000.
    let inner = targets(ProtocolFamily::OpenAiCompatible)?;
    let with_window: Arc<dyn ProductTargetAuthority> = Arc::new(MissingOutputLimitTargets {
        inner: Arc::clone(&inner),
        context_tokens: Some(128_000),
    });
    let step = StepNumber::new(1).ok_or("step")?;
    let (continuation, _scratch) = DurableContinuation::empty_for_test("null-limit-known")?;
    let mut plan = ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::OpenAiCompatible,
            first_target: Some(with_window.issue().map_err(|error| error.to_string())?),
            targets: with_window,
        },
        "hello".into(),
        cache_key("null_limit_known")?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation,
        step,
    );
    let planned = plan
        .plan(step, 1, HistoryGeneration::new(1))
        .map_err(|error| error.detail)?;
    match planned.request {
        grapt_provider::ProviderRequest::OpenAiCompatible(req) => {
            assert_eq!(req.max_tokens.map(|m| m.value()), Some(32_000));
        }
        other => return Err(format!("expected OpenAiCompatible request, got {other:?}")),
    }

    // Unknown window with null/missing output limit leaves max_tokens as None (never refuses).
    let no_window: Arc<dyn ProductTargetAuthority> = Arc::new(MissingOutputLimitTargets {
        inner,
        context_tokens: None,
    });
    let (continuation, _scratch2) = DurableContinuation::empty_for_test("null-limit-unknown")?;
    let mut plan = ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::OpenAiCompatible,
            first_target: Some(no_window.issue().map_err(|error| error.to_string())?),
            targets: no_window,
        },
        "hello".into(),
        cache_key("null_limit_unknown")?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation,
        step,
    );
    let planned = plan
        .plan(step, 1, HistoryGeneration::new(1))
        .map_err(|error| error.detail)?;
    match planned.request {
        grapt_provider::ProviderRequest::OpenAiCompatible(req) => {
            assert_eq!(req.max_tokens, None);
        }
        other => return Err(format!("expected OpenAiCompatible request, got {other:?}")),
    }
    Ok(())
}

#[test]
fn muse_reasoning_replay_stays_scoped_and_hook_safe() -> Result<(), String> {
    use grapt_provider::CompatibleReasoningReplay;
    use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};

    let pin = LensPin::new(LensId::Muse, LensVersion::V1, HostShell::PosixSh);
    let compiled = crate::tools::selection::compile_builtin_lens_for_pin(
        pin,
        ProtocolFamily::OpenAiCompatible,
        false,
        None,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(compiled.pin(), pin);
    assert!(compiled.vocabulary().is_closed());

    let muse_targets = targets_for(
        ProtocolFamily::OpenAiCompatible,
        "custom",
        "muse-glimmer-1.5",
    )?;
    let muse_target = muse_targets.issue().map_err(|e| e.to_string())?;
    let non_muse_target = targets(ProtocolFamily::OpenAiCompatible)?
        .issue()
        .map_err(|e| e.to_string())?;
    assert!(ProductPlan::should_force_muse_reasoning(
        pin,
        ProtocolFamily::OpenAiCompatible,
        &muse_target
    ));
    assert!(!ProductPlan::should_force_muse_reasoning(
        pin,
        ProtocolFamily::OpenAiCompatible,
        &non_muse_target
    ));
    assert!(!ProductPlan::should_force_muse_reasoning(
        pin,
        ProtocolFamily::WatsonxChat,
        &muse_target
    ));

    // Post-hook empty tools (`has_tools = false`) still preserves endpoint
    // capability `ReasoningContent` on the built request (matching the capability
    // check in `routes/request_validation.rs`; `routes/body.rs` suppresses wire
    // `reasoning_content` emission when tools are empty).
    let step = StepNumber::new(1).ok_or("step")?;
    let (continuation, _scratch) = DurableContinuation::empty_for_test("muse-hook-empty")?;
    let plan = ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::OpenAiCompatible,
            first_target: None,
            targets: muse_targets,
        },
        "hello".into(),
        cache_key("muse_hook_empty")?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation,
        step,
    );
    let force_after_empty_hook =
        plan.sync_lens_vocab(pin, compiled.vocabulary(), &muse_target, false);
    assert!(force_after_empty_hook);
    let forced = plan
        .test_provider_request_with_reasoning(&muse_target, force_after_empty_hook)
        .map_err(|e| e.detail)?;
    match forced {
        grapt_provider::ProviderRequest::OpenAiCompatible(req) => {
            assert_eq!(
                req.reasoning_replay,
                CompatibleReasoningReplay::ReasoningContent
            );
        }
        other => return Err(format!("expected OpenAiCompatible, got {other:?}")),
    }
    let force_non_muse = plan.sync_lens_vocab(pin, compiled.vocabulary(), &non_muse_target, true);
    assert!(!force_non_muse);

    Ok(())
}

#[test]
fn google_lens_reserves_collisions() -> Result<(), String> {
    use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};
    let pin = LensPin::new(LensId::Google, LensVersion::V1, HostShell::PosixSh);
    let g = crate::tools::selection::compile_builtin_lens_for_pin(
        pin,
        ProtocolFamily::GoogleGemini,
        false,
        None,
    )
    .map_err(|e| e.to_string())?;
    assert!(
        g.vocabulary().collision_for("EDIT").is_some()
            && g.vocabulary().collision_for("REPLACE") == Some("replace")
    );
    let offerings = super::tool_catalog::ToolOfferings::new(std::sync::Arc::new(
        grapt_extensions::mcp::PublishedTools::default(),
    ));
    let mut excluded = Vec::new();
    let colliding: Vec<_> = [
        "replace",
        "READ_FILE",
        "Run_Shell_Command",
        "Apply_Patch",
        "mcp_safe",
    ]
    .into_iter()
    .map(|n| grapt_provider::ToolDefinition {
        name: n.into(),
        description: None,
        input_schema: "{}".into(),
        input_format: grapt_provider::ToolInputFormat::Json,
    })
    .collect();
    let assembled = offerings.assemble_tools(
        g.definitions(),
        g.vocabulary(),
        None,
        &colliding,
        &mut excluded,
    );
    assert!(assembled.iter().any(|t| t.name == "mcp_safe") && excluded.len() == 4);
    Ok(())
}

#[test]
fn assemble_tools_enforces_canonical_deny_rules_through_renamed_lens_and_preserves_canonical_externals(
) -> Result<(), String> {
    use grapt_engine::tool_lens::LensVocabulary;
    use grapt_permission::preset::{Preset, ShellContainment};
    use grapt_provider::ToolDefinition;
    use grapt_types::SessionMode;

    let make_def = |name: &str| ToolDefinition {
        name: name.to_owned(),
        description: Some(format!("tool {name}")),
        input_schema: r#"{"type":"object","properties":{}}"#.to_owned(),
        input_format: grapt_provider::ToolInputFormat::Json,
    };

    // 1. Renamed lens (Anthropic-style wire names): assemble_tools must withhold
    //    Edit, Write, and Bash when canonical policy denies edit/write/bash,
    //    while keeping Read and non-colliding MCP tools, and excluding case-colliding
    //    external tools.
    let renamed_vocab = LensVocabulary::from_pairs([
        ("read", "Read"),
        ("edit", "Edit"),
        ("write", "Write"),
        ("shell", "Bash"),
    ])
    .map_err(|error| error.to_string())?;
    let renamed_builtins = vec![
        make_def("Read"),
        make_def("Edit"),
        make_def("Write"),
        make_def("Bash"),
    ];
    let external_offered = vec![make_def("READ"), make_def("mcp__docs__search")];

    let doc = grapt_extensions::CatalogDocument {
        directory: "/repo".into(),
        source: "/home/user/grapt.json".into(),
        origin: grapt_plugin::PluginOrigin::UserGlobal,
        value: grapt_config::decode(
            br#"{"permission":{"edit":"deny","bash":"deny","write":"deny"}}"#,
            grapt_extensions::bounds().map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?
        .into_value(),
    };
    let explicit_deny = crate::permission_preset::ResolvedPolicy::for_test_with_documents(
        Preset::Maintainer,
        SessionMode::Implement,
        &[doc],
    )
    .map_err(|e| e.to_string())?;
    let inspect = crate::permission_preset::ResolvedPolicy::for_test(
        Preset::Inspect,
        SessionMode::Implement,
        ShellContainment::Contained,
    );

    for (policy, expect_mcp) in [(explicit_deny, true), (inspect, false)] {
        let mut offerings = super::tool_catalog::ToolOfferings::new(std::sync::Arc::new(
            grapt_extensions::mcp::PublishedTools::default(),
        ));
        offerings.policy = Some(policy);
        let mut excluded = Vec::new();
        let assembled = offerings.assemble_tools(
            &renamed_builtins,
            &renamed_vocab,
            None,
            &external_offered,
            &mut excluded,
        );
        let names: Vec<&str> = assembled.iter().map(|t| t.name.as_str()).collect();
        assert!(
            names.contains(&"Read"),
            "Read must remain offered: {names:?}"
        );
        assert_eq!(
            names.contains(&"mcp__docs__search"),
            expect_mcp,
            "MCP tool visibility must follow preset policy: {names:?}"
        );
        assert!(
            !names.contains(&"Edit") && !names.contains(&"Write") && !names.contains(&"Bash"),
            "canonical deny policy must withhold renamed wire tools: {names:?}"
        );
        assert!(
            !names.contains(&"READ"),
            "case-colliding external tool must be withheld on renamed lens: {names:?}"
        );
        assert!(
            excluded.iter().any(|(name, _)| name == "READ"),
            "withheld colliding external tool must be reported in exclusions"
        );
    }

    Ok(())
}

#[test]
fn canonical_lens_preserves_case_variant_mcp_tools() -> Result<(), String> {
    let canonical = crate::tools::selection::compile_builtin_lens(
        ProtocolFamily::AnthropicMessages,
        true,
        false,
    )
    .map_err(|error| error.to_string())?;
    let offerings = super::tool_catalog::ToolOfferings::new(std::sync::Arc::new(
        grapt_extensions::mcp::PublishedTools::default(),
    ));
    let mut excluded = Vec::new();
    let case_variant_mcp = vec![grapt_provider::ToolDefinition {
        name: "Web_fetch".to_owned(),
        description: Some("case-variant external tool".to_owned()),
        input_schema: r#"{"type":"object","properties":{}}"#.to_owned(),
        input_format: grapt_provider::ToolInputFormat::Json,
    }];
    let assembled = offerings.assemble_tools(
        canonical.definitions(),
        canonical.vocabulary(),
        None,
        &case_variant_mcp,
        &mut excluded,
    );
    assert!(
        assembled.iter().any(|tool| tool.name == "Web_fetch"),
        "canonical@2 must preserve case-variant MCP tools"
    );
    assert!(excluded.is_empty());
    Ok(())
}

#[test]
fn closed_openai_lens_withholds_case_variant_external_collisions() {
    use grapt_types::tool_lens::LensId;
    // Closed openai@1 lens withholds case-variant external collisions (Invariant 9).
    let openai = crate::tools::selection::compile_builtin_lens_for_pin(
        grapt_types::tool_lens::LensPin::new(
            LensId::OpenAi,
            grapt_types::tool_lens::LensVersion::V1,
            grapt_types::tool_lens::HostShell::PosixSh,
        ),
        ProtocolFamily::OpenAiResponses,
        false,
        None,
    )
    .ok();
    assert!(openai.is_some());
    if let Some(openai) = openai {
        let offerings = super::tool_catalog::ToolOfferings::new(std::sync::Arc::new(
            grapt_extensions::mcp::PublishedTools::default(),
        ));
        let mut excluded = Vec::new();
        let colliding: Vec<_> = ["Apply_Patch", "Edit", "Shell", "custom_ok"]
            .into_iter()
            .map(|name| grapt_provider::ToolDefinition {
                name: name.to_owned(),
                description: Some("external tool".to_owned()),
                input_schema: r#"{"type":"object","properties":{}}"#.to_owned(),
                input_format: grapt_provider::ToolInputFormat::Json,
            })
            .collect();
        let assembled = offerings.assemble_tools(
            openai.definitions(),
            openai.vocabulary(),
            None,
            &colliding,
            &mut excluded,
        );
        assert!(!assembled
            .iter()
            .any(|t| matches!(t.name.as_str(), "Apply_Patch" | "Edit" | "Shell")));
        assert!(assembled.iter().any(|t| t.name == "custom_ok"));
        assert_eq!(excluded.len(), 3);
    }
}

#[test]
fn anthropic_closed_lens_blocks_reserved_mcp_collisions() -> Result<(), String> {
    use grapt_types::tool_lens::LensId;
    // Closed anthropic@1 lens withholds case-variant collisions for BOTH wire (`bash`, `agent`)
    // AND canonical (`apply_patch`, `exec_command`) built-in names.
    let anth = crate::tools::selection::compile_builtin_lens_for_pin(
        grapt_types::tool_lens::LensPin::new(
            LensId::Anthropic,
            grapt_types::tool_lens::LensVersion::V1,
            grapt_types::tool_lens::HostShell::PosixSh,
        ),
        ProtocolFamily::AnthropicMessages,
        false,
        None,
    )
    .map_err(|e| e.to_string())?;
    let offerings = super::tool_catalog::ToolOfferings::new(std::sync::Arc::new(
        grapt_extensions::mcp::PublishedTools::default(),
    ));
    let mut excluded = Vec::new();
    let colliding: Vec<_> = ["bash", "AGENT", "Apply_Patch", "Exec_Command", "mcp_safe"]
        .into_iter()
        .map(|name| grapt_provider::ToolDefinition {
            name: name.to_owned(),
            description: Some("external tool".to_owned()),
            input_schema: r#"{"type":"object","properties":{}}"#.to_owned(),
            input_format: grapt_provider::ToolInputFormat::Json,
        })
        .collect();
    let assembled = offerings.assemble_tools(
        anth.definitions(),
        anth.vocabulary(),
        None,
        &colliding,
        &mut excluded,
    );
    assert!(assembled.iter().any(|t| t.name == "mcp_safe"));
    assert_eq!(excluded.len(), 4);
    Ok(())
}

struct EffortVariantTargets {
    registry: ModelRegistry,
    provider: ProviderId,
    model: ModelId,
    route: ModelRouteId,
    variant: grapt_types::ModelVariantId,
}

impl EffortVariantTargets {
    fn new(initial: &str) -> Result<Arc<Self>, String> {
        let provider = ProviderId::new("openai").ok_or("provider")?;
        let model = ModelId::new("gpt-5-codex").ok_or("model")?;
        let base = BaseModelId::new("gpt-5-codex").ok_or("base")?;
        let family = ModelFamilyId::new("openai").ok_or("family")?;
        let records = ["low", "medium", "high"]
            .into_iter()
            .map(|v| {
                Ok(ModelCatalogRecord::new(
                    provider.clone(),
                    model.clone(),
                    base.clone(),
                    family.clone(),
                    Some(grapt_types::ModelVariantId::new(v).ok_or("var")?),
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let catalog =
            ModelCatalog::load(ModelCatalogVersion::new("effort-test").ok_or("v")?, records)
                .ok_or("catalog")?;
        Ok(Arc::new(Self {
            registry: ModelRegistry::install(catalog),
            provider,
            model,
            route: ModelRouteId::new("route_effort").ok_or("route")?,
            variant: grapt_types::ModelVariantId::new(initial).ok_or("initial")?,
        }))
    }
}

impl ProductTargetAuthority for EffortVariantTargets {
    fn model_output_limit(&self) -> Result<grapt_provider::MaxOutputTokens, OutputLimitError> {
        grapt_provider::MaxOutputTokens::new(16_384).ok_or(OutputLimitError::ZeroLimit)
    }
    fn context_tokens(&self) -> Option<u64> {
        Some(128_000)
    }
    fn protocol_family(&self) -> ProtocolFamily {
        ProtocolFamily::ChatGptCodex
    }
    fn effort_policy(&self) -> grapt_provider::EffortPolicy {
        grapt_provider::EffortPolicy {
            mode: grapt_provider::EffortMode::Chronological,
            default: Some(grapt_provider::ReasoningEffort::Medium),
        }
    }
    fn issue(&self) -> Result<ResolvedModelTarget, TargetError> {
        self.registry
            .issue(
                &self.provider,
                &self.model,
                Some(&self.variant),
                RoutingRequest {
                    route: self.route.clone(),
                    account: AccountId::new("acct_effort")
                        .ok_or_else(|| TargetError::Fixture("acct".into()))?,
                    credential_version: CredentialVersion::new("v1")
                        .ok_or_else(|| TargetError::Fixture("cred".into()))?,
                    policy: PolicyVersion::new("pol_effort")
                        .ok_or_else(|| TargetError::Fixture("pol".into()))?,
                },
            )
            .map_err(|e| TargetError::Fixture(format!("{e:?}")))
    }
}

fn append_session_event_for_test(
    store: &mut grapt_store::EventStore,
    session: &SessionId,
    id: &str,
    kind: &'static str,
    ver: u32,
    created_ms: i64,
    data: &serde_json::Value,
) -> Result<(), String> {
    let aggregate = grapt_store::AggregateId::Session(session.clone());
    let writer = store.fencing_token(&aggregate).map_err(|e| e.to_string())?;
    let id: grapt_types::EventId = id
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let version = grapt_types::EventVersion::new(ver).ok_or("ver")?;
    store
        .append(
            grapt_store::AppendInput {
                id: &id,
                aggregate,
                writer,
                kind_name: kind,
                version,
                created_ms,
                data,
            },
            &mut [],
        )
        .map_err(|e| e.to_string())?
        .1
        .discard();
    Ok(())
}

fn capture_test_artifact(
    artifacts: &impl grapt_store::artifact::ArtifactStore,
    bytes: &[u8],
) -> Result<grapt_types::ArtifactRef, String> {
    use grapt_store::artifact::{ArtifactKind, CaptureBound, Sensitivity};
    let bound = CaptureBound::new(64 * 1024, 4096).ok_or("bound")?;
    artifacts
        .capture(
            std::io::Cursor::new(bytes),
            bound,
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        )
        .map(|c| c.reference().clone())
        .map_err(|e| e.to_string())
}

fn append_content_for_test(
    store: &mut grapt_store::EventStore,
    session: &grapt_types::SessionId,
    (id, ts): (&str, i64),
    message: grapt_types::MessageId,
    ordinal: u64,
    kind: grapt_types::ContentKind,
    art: grapt_types::ArtifactRef,
) -> Result<(), String> {
    use grapt_store::event::session_message::{encode_appended, ContentAppendedFact};
    use grapt_types::{CaptureDisposition, ContentOrdinal, NormalizedContentItem};
    let item = NormalizedContentItem::new(ContentOrdinal::new(ordinal), kind, art);
    let data = encode_appended(
        &ContentAppendedFact::new(message, item, CaptureDisposition::Complete)
            .map_err(|e| e.to_string())?,
    );
    append_session_event_for_test(store, session, id, "session.content.appended", 1, ts, &data)
}

fn append_effort_tool_for_test(
    store: &mut grapt_store::EventStore,
    session: &grapt_types::SessionId,
    artifacts: &impl grapt_store::artifact::ArtifactStore,
    (step, ts, ordinal): (u32, i64, u64),
    (attempt, message, call_str): (grapt_types::PhysicalAttemptId, grapt_types::MessageId, &str),
) -> Result<(), String> {
    use grapt_store::event::{session_tool_identity, session_tool_terminal};
    use grapt_types::{
        CaptureDisposition, ContentKind, ToolCallId, ToolDefinitionId, ToolExecution,
        ToolTerminalArtifact, ToolTerminalOutcome,
    };
    let call = ToolCallId::new(call_str).ok_or("call")?;
    let started = session_tool_identity::encode(&session_tool_identity::ToolInputIdentity {
        session: session.clone(),
        message: message.clone(),
        call: call.clone(),
        tool: ToolDefinitionId::new("read_file").ok_or("tool")?,
        execution: ToolExecution::Local,
    });
    let (cs, ca, tm) = (
        format!("evt_eff_{step}_cs"),
        format!("evt_eff_{step}_ca"),
        format!("evt_eff_{step}_term"),
    );
    append_session_event_for_test(
        store,
        session,
        &cs,
        "session.tool.input.started",
        2,
        ts + 4,
        &started,
    )?;
    let call_art = capture_test_artifact(artifacts, br#"{"path":"a.rs"}"#)?;
    append_content_for_test(
        store,
        session,
        (&ca, ts + 5),
        message,
        ordinal,
        ContentKind::Tool { call: call.clone() },
        call_art,
    )?;
    let out_art = capture_test_artifact(artifacts, b"ok")?;
    let output = ToolTerminalArtifact::new(out_art, CaptureDisposition::Complete);
    let terminal = session_tool_terminal::encode(&session_tool_terminal::ToolTerminalFact::new(
        attempt,
        call,
        ToolTerminalOutcome::Completed { output },
    ));
    append_session_event_for_test(
        store,
        session,
        &tm,
        "session.tool.terminal",
        1,
        ts + 6,
        &terminal,
    )
}

fn append_effort_step_for_test(
    continuation: &DurableContinuation,
    step: u32,
    attempt_id: &str,
    variant: &str,
    text: Option<&str>,
    tool_call_id: Option<&str>,
    truncated: bool,
) -> Result<(), String> {
    use grapt_store::event::{session_message, session_step_ended};
    use grapt_types::{
        AgentId, ContentKind, MessageId, ModelVariantId, PhysicalAttemptId,
        ProviderCompletionDisposition,
    };
    let (attempt_id, variant) = (attempt_id.to_owned(), variant.to_owned());
    let (text, tool_call_id) = (text.map(str::to_owned), tool_call_id.map(str::to_owned));
    continuation.on_writer_for_test(move |inbox, session, artifacts| -> Result<(), String> {
        let store = inbox.store_mut();
        let attempt = PhysicalAttemptId::new(attempt_id).ok_or("attempt")?;
        let step_num = StepNumber::new(step).ok_or("step")?;
        let message: MessageId = format!("msg_eff_step_{step}")
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        let selection = session_message::AssistantSelection::new(
            AgentId::new("build").ok_or("agent")?,
            ProviderId::new("openai").ok_or("provider")?,
            ModelId::new("gpt-5-codex").ok_or("model")?,
            ModelVariantId::new(&variant),
        );
        let ts = i64::from(step) * 100;
        let opened = session_message::encode_opened(
            &session_message::AssistantMessageOpenedFact::new(
                attempt.clone(),
                step_num,
                message.clone(),
            )
            .with_selection(selection),
        );
        append_session_event_for_test(
            store,
            session,
            &format!("evt_eff_{step}_open"),
            "session.assistant-message.opened",
            2,
            ts + 1,
            &opened,
        )?;
        let mut ordinal = 0u64;
        if let Some(body) = text {
            let art = capture_test_artifact(artifacts, body.as_bytes())?;
            append_content_for_test(
                store,
                session,
                (&format!("evt_eff_{step}_ta"), ts + 3),
                message.clone(),
                ordinal,
                ContentKind::Text,
                art,
            )?;
            ordinal += 1;
        }
        if let Some(call_str) = tool_call_id {
            append_effort_tool_for_test(
                store,
                session,
                artifacts,
                (step, ts, ordinal),
                (attempt, message, &call_str),
            )?;
        }
        if truncated {
            let ended = session_step_ended::encode(&session_step_ended::StepEndedFact::new(
                step_num,
                ProviderCompletionDisposition::Truncated,
            ));
            append_session_event_for_test(
                store,
                session,
                &format!("evt_eff_{step}_end"),
                "session.step.ended",
                2,
                ts + 7,
                &ended,
            )?;
        }
        Ok(())
    })?
}

fn commit_mail_batch_for_test(
    continuation: &DurableContinuation,
    step: StepNumber,
    attempt_id: &str,
    mail_batch: grapt_session::inbox::operation_mail::OperationMailBatch,
) -> Result<(), String> {
    let attempt_id = attempt_id.to_owned();
    continuation.on_writer_for_test(move |inbox, session, _| -> Result<(), String> {
        use grapt_store::{
            AggregateId, AttemptRecordCeiling, EventStore, ReserveInput, TerminalCoordinates,
        };
        use grapt_types::{
            AttemptOrdinal, BoundedAttemptId, BoundedSessionId, DurableAttemptReceipt,
            PhysicalAttemptId, RequestSentMarker, ReservedMarker, Timestamp,
        };
        let writer = inbox
            .store()
            .fencing_token(&AggregateId::Session(session.clone()))
            .map_err(|e| e.to_string())?;
        let attempt = PhysicalAttemptId::new(attempt_id).ok_or("attempt")?;
        let max = std::num::NonZeroU32::new(1024 * 1024).ok_or("nz")?;
        let (ceiling, now) = (AttemptRecordCeiling::new(max), Timestamp::from_millis(200));
        let receipt = DurableAttemptReceipt::reserved(
            BoundedAttemptId::new(attempt.clone(), max).map_err(|e| format!("{e:?}"))?,
            BoundedSessionId::new(session.clone(), max).map_err(|e| format!("{e:?}"))?,
            step,
            AttemptOrdinal::new(1).ok_or("ord")?,
            ReservedMarker::new(now),
        );
        let terminal = TerminalCoordinates::new(
            "evt_m2_term"
                .parse()
                .map_err(|e: grapt_types::IdError| e.to_string())?,
            200,
        );
        let tx = inbox
            .store_mut()
            .governed_transaction()
            .map_err(|e| e.to_string())?;
        EventStore::reserve_attempt_receipt_within(
            &tx,
            &ReserveInput {
                receipt: &receipt,
                writer,
                terminal: &terminal,
                ceiling,
            },
        )
        .map_err(|e| e.to_string())?;
        EventStore::permit_attempt_send_within(
            &tx,
            &attempt,
            writer,
            ceiling,
            RequestSentMarker::new(now),
        )
        .map_err(|e| e.to_string())?;
        mail_batch
            .capture_within(&tx, &attempt, step, writer, ceiling, 200)
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?.discard();
        Ok(())
    })?
}

fn effort_plan(
    targets: Arc<EffortVariantTargets>,
    continuation: DurableContinuation,
    prompt: &str,
    label: &str,
) -> Result<ProductPlan, String> {
    Ok(ProductPlan::new(
        crate::production::PlanRoute {
            family: ProtocolFamily::ChatGptCodex,
            first_target: Some(targets.issue().map_err(|e| e.to_string())?),
            targets,
        },
        prompt.into(),
        cache_key(label)?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        continuation,
        StepNumber::new(1).ok_or("step1")?,
    ))
}

#[test]
fn mid_turn_effort_update_stays_after_pending_mail_and_matches_replay_verbatim(
) -> Result<(), String> {
    use grapt_provider::{CodexInputItem, ReasoningEffort};
    let (continuation, _scratch) =
        DurableContinuation::with_prompt_for_test("effort-mail-order", "inspect")?;
    append_effort_step_for_test(
        &continuation,
        1,
        "pat_m_1",
        "high",
        None,
        Some("call_m1"),
        false,
    )?;
    continuation.queue_agent_mail_for_test(&["background update".to_owned()])?;

    let targets = EffortVariantTargets::new("low")?;
    let (step2, step3) = (
        StepNumber::new(2).ok_or("s2")?,
        StepNumber::new(3).ok_or("s3")?,
    );
    let mut live_plan = effort_plan(
        targets.clone(),
        continuation.reopen_for_test(),
        "inspect",
        "effort_mail_order",
    )?;
    let live = live_plan
        .plan(step2, 1, HistoryGeneration::new(1))
        .map_err(|e| e.detail)?;
    let live_items = crate::continuation::admission::input(&live.request).to_vec();
    let mail_pos = live_items
        .iter()
        .position(
            |i| matches!(i, CodexInputItem::Message(m) if m.content.contains("background update")),
        )
        .ok_or("mail")?;
    let eff_pos = live_items
        .iter()
        .rposition(|i| matches!(i, CodexInputItem::EffortUpdate(ReasoningEffort::Low)))
        .ok_or("effort")?;
    assert_eq!(eff_pos, live_items.len() - 1);
    assert!(mail_pos < eff_pos);

    let mail_batch = live.operation_mail.ok_or("expected operation mail batch")?;
    commit_mail_batch_for_test(&continuation, step2, "pat_m_2", mail_batch)?;
    append_effort_step_for_test(
        &continuation,
        2,
        "pat_m_2",
        "low",
        None,
        Some("call_m2"),
        false,
    )?;

    let mut replay_plan = effort_plan(targets, continuation, "inspect", "effort_mail_order")?;
    let replay = replay_plan
        .plan(step3, 1, HistoryGeneration::new(1))
        .map_err(|e| e.detail)?;
    assert_eq!(
        &crate::continuation::admission::input(&replay.request)[..live_items.len()],
        &live_items[..]
    );
    Ok(())
}

#[test]
fn mid_turn_effort_update_stays_after_truncation_cue_and_matches_replay_verbatim(
) -> Result<(), String> {
    use grapt_provider::{CodexInputItem, ReasoningEffort};
    let (continuation, _scratch) =
        DurableContinuation::with_prompt_for_test("effort-cue-order", "write code")?;
    append_effort_step_for_test(
        &continuation,
        1,
        "pat_c_1",
        "high",
        Some("partial answer"),
        None,
        true,
    )?;

    let targets = EffortVariantTargets::new("low")?;
    let (step2, step3) = (
        StepNumber::new(2).ok_or("s2")?,
        StepNumber::new(3).ok_or("s3")?,
    );
    let mut live_plan = effort_plan(
        targets.clone(),
        continuation.reopen_for_test(),
        "write code",
        "effort_cue_order",
    )?;
    assert!(live_plan.output_continuation(grapt_runtime::OutputContinuation::Partial));
    let live = live_plan
        .plan(step2, 1, HistoryGeneration::new(1))
        .map_err(|e| e.detail)?;
    let live_items = crate::continuation::admission::input(&live.request).to_vec();
    let cue_pos = live_items.iter().position(|i| matches!(i, CodexInputItem::Message(m) if m.content.contains("[Output limit recovery]"))).ok_or("cue")?;
    let eff_pos = live_items
        .iter()
        .rposition(|i| matches!(i, CodexInputItem::EffortUpdate(ReasoningEffort::Low)))
        .ok_or("effort")?;
    assert_eq!(eff_pos, live_items.len() - 1);
    assert!(cue_pos < eff_pos);

    continuation.on_writer_for_test(move |inbox, session, _| -> Result<(), String> {
        let data = grapt_store::event::request_cache::encode(
            &grapt_store::event::request_cache::RequestCacheFact {
                attempt: grapt_types::PhysicalAttemptId::new("pat_c_2").ok_or("attempt")?,
                step: step2,
                fingerprint: None,
            },
        );
        append_session_event_for_test(
            inbox.store_mut(),
            session,
            "evt_eff_cue_req2",
            "session.request.cache",
            1,
            199,
            &data,
        )
    })??;
    append_effort_step_for_test(
        &continuation,
        2,
        "pat_c_2",
        "low",
        None,
        Some("call_c2"),
        false,
    )?;

    let mut replay_plan = effort_plan(targets, continuation, "write code", "effort_cue_order")?;
    let replay = replay_plan
        .plan(step3, 1, HistoryGeneration::new(1))
        .map_err(|e| e.detail)?;
    assert_eq!(
        &crate::continuation::admission::input(&replay.request)[..live_items.len()],
        &live_items[..]
    );
    Ok(())
}

pub(crate) fn publication(
    server: &str,
    definitions: Vec<grapt_provider::ToolDefinition>,
    refresh_failed: bool,
) -> Result<grapt_extensions::mcp::PublishedTools, Box<dyn std::error::Error>> {
    let mut published = grapt_extensions::mcp::PublishedTools {
        definitions,
        refresh_failed,
        ..Default::default()
    };
    for definition in &published.definitions {
        published.routes.insert(
            definition.name.clone(),
            grapt_extensions::mcp::McpRoute {
                description: definition.description.clone(),
                output_schema: None,
                server: server.into(),
                tool: grapt_mcp::McpToolName::new(&definition.name).ok_or("tool")?,
                launch: grapt_extensions::mcp::LaunchIdentity {
                    declaration: std::sync::Arc::new(grapt_extensions::mcp::Declaration::Disabled),
                    program: "fixture".into(),
                    cwd: "/fixture".into(),
                    arguments: Vec::new(),
                    incarnation: 1,
                },
            },
        );
    }
    if server == "epoch-fixture" && !published.definitions.is_empty() {
        published.instructions.insert(
            "epoch-fixture".into(),
            "Use fixture_lookup for exact record identifiers.".into(),
        );
    }
    Ok(published)
}

#[test]
fn stateengine_needs_an_eligible_authorized_route() -> Result<(), Box<dyn std::error::Error>> {
    use super::tool_catalog::ToolOfferings;
    let name = "mcp__stateengine__msg";
    let definition = grapt_provider::ToolDefinition {
        name: name.into(),
        input_format: grapt_provider::ToolInputFormat::Json,
        description: None,
        input_schema: r#"{"type":"object"}"#.into(),
    };
    let mut published = publication("stateengine", vec![definition.clone()], false)?;
    let mut offerings = ToolOfferings::new(Arc::new(published.clone()));
    let peer = |offerings: &ToolOfferings| -> Result<_, Box<dyn std::error::Error>> {
        let offered = offerings
            .eligible_offered(&mut Vec::new())
            .map_err(|error| error.detail)?;
        Ok(offerings
            .stateengine(&offered)
            .map_err(|error| error.detail)?)
    };
    assert_eq!(peer(&offerings)?.tools, [name]);
    assert!(peer(&offerings)?.atlas.is_none());
    offerings.text_only = true;
    assert!(peer(&offerings)?.tools.is_empty());
    offerings.text_only = false;
    offerings.policy = Some(openai_test_policy(Some(&["read"])));
    assert!(peer(&offerings)?.tools.is_empty());
    published.definitions[0].input_schema = "null".into();
    assert!(peer(&ToolOfferings::new(Arc::new(published)))?
        .tools
        .is_empty());
    let mut wrapped = publication("stateengine", vec![definition.clone()], false)?;
    wrapped
        .instructions
        .insert("stateengine".into(), "wrapped guidance".into());
    wrapped.codemode_servers.insert("stateengine".into());
    let wrapped = ToolOfferings::new(Arc::new(wrapped));
    assert!(wrapped
        .mcp_guidance(false)
        .map_err(|e| e.detail)?
        .contains("wrapped guidance"));
    assert!(peer(&wrapped)?.server_guidance.is_empty());
    let execute = wrapped
        .eligible_offered(&mut Vec::new())
        .map_err(|e| e.detail)?;
    let vocab = |tools: &[_]| {
        grapt_engine::tool_lens::LensVocabulary::canonical()
            .with_external_restrictions(wrapped.external_restrictions(tools, None))
    };
    assert!(vocab(&execute).external_unavailable(name, false));
    assert!(!vocab(&execute).external_unavailable(name, true));
    assert!(vocab(&[]).external_unavailable(name, true));
    let unrelated = publication("other", vec![definition], false)?;
    assert!(peer(&ToolOfferings::new(Arc::new(unrelated)))?
        .tools
        .is_empty());
    Ok(())
}

#[test]
fn plan_mode_never_advertises_the_peer_cli() -> Result<(), Box<dyn std::error::Error>> {
    let atlas = grapt_provider::ToolDefinition {
        name: "stateengine_atlas".into(),
        input_format: grapt_provider::ToolInputFormat::Json,
        description: None,
        input_schema: "{}".into(),
    };
    let published = publication("stateengine", vec![atlas], false)?;
    let mut offerings = super::tool_catalog::ToolOfferings::new(Arc::new(published));
    offerings.stateengine_cli = true;
    let mut policy = openai_test_policy(None);
    for mode in [
        grapt_types::SessionMode::Implement,
        grapt_types::SessionMode::Plan,
    ] {
        policy.mode = mode;
        offerings.policy = Some(policy.clone());
        let peer = offerings
            .stateengine(&offerings.published.definitions)
            .map_err(|e| e.detail)?;
        assert_eq!(peer.cli, mode == grapt_types::SessionMode::Implement);
    }
    Ok(())
}

fn openai_test_policy(allow: Option<&[&str]>) -> crate::permission_preset::ResolvedPolicy {
    let pol = crate::permission_preset::ResolvedPolicy::for_test(
        grapt_permission::preset::Preset::Maintainer,
        grapt_types::SessionMode::Implement,
        grapt_permission::preset::ShellContainment::Contained,
    );
    allow.map_or(pol.clone(), |tools| pol.with_agent_tools(tools))
}

fn openai_plan_tools(
    lens: grapt_types::tool_lens::LensId,
    allow: Option<&[&str]>,
    shell_desc: Option<String>,
    hook: Option<HookEdit>,
    text_only: bool,
    with_external: bool,
) -> Result<
    (
        Vec<grapt_provider::ToolDefinition>,
        grapt_engine::tool_lens::LensVocabulary,
    ),
    Box<dyn std::error::Error>,
> {
    let step = StepNumber::new(1).ok_or("step")?;
    let concrete = targets(ProtocolFamily::OpenAiResponses)?;
    let first = concrete.issue()?;
    let (continuation, _scratch) =
        DurableContinuation::with_prompt_for_test("openai-guard", "run tests")?;
    let vocab_handle = continuation.lens_vocabulary_handle();
    let mut published = grapt_extensions::mcp::PublishedTools::default();
    if with_external {
        published.definitions.push(grapt_provider::ToolDefinition {
            input_format: grapt_provider::ToolInputFormat::Json,
            name: "ext_mcp_tool".into(),
            description: Some("external tool".into()),
            input_schema: r#"{"type":"object","properties":{}}"#.into(),
        });
    }
    let mut plan = ProductPlan::new(
        PlanRoute {
            family: ProtocolFamily::OpenAiResponses,
            first_target: Some(first),
            targets: concrete,
        },
        "run tests".into(),
        cache_key("openai_guard")?,
        Arc::new(published),
        continuation,
        step,
    )
    .with_tool_lens(grapt_types::tool_lens::LensSelection::Pinned(lens))
    .with_policy(openai_test_policy(allow));
    if let Some(desc) = shell_desc {
        plan = plan.with_shell_description(desc);
    }
    if let Some(edit) = hook {
        plan = plan.with_hook_edit(edit);
    }
    if text_only {
        plan = plan.text_only();
    }
    let planned = plan
        .plan(step, 1, HistoryGeneration::new(1))
        .map_err(|e| e.detail)?;
    Ok((planned.request.tools().to_vec(), vocab_handle()))
}

#[test]
fn openai_lens_coding_request_retains_shell_when_write_stdin_withheld_or_exec_ineligible(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::tool_lens::{HostShell, LensId};
    fn names(defs: &[grapt_provider::ToolDefinition]) -> Vec<&str> {
        defs.iter().map(|t| t.name.as_str()).collect()
    }
    let (no_stdin, _) = openai_plan_tools(
        LensId::OpenAi,
        Some(&["read", "apply_patch", "exec_command", "shell"]),
        None,
        None,
        false,
        false,
    )?;
    assert!(
        names(&no_stdin).contains(&"shell")
            && names(&no_stdin).contains(&"exec_command")
            && !names(&no_stdin).contains(&"write_stdin")
    );
    let (both, _) = openai_plan_tools(
        LensId::OpenAi,
        Some(&[
            "read",
            "apply_patch",
            "exec_command",
            "write_stdin",
            "shell",
        ]),
        None,
        None,
        false,
        false,
    )?;
    assert_eq!(
        names(&both).contains(&"shell"),
        HostShell::current_default() != HostShell::PosixSh
    );
    let (recovered, _) = openai_plan_tools(
        LensId::OpenAi,
        None,
        Some("x".repeat(grapt_provider::tool_eligibility::MAX_TOOL_DESCRIPTION_BYTES + 1)),
        None,
        false,
        false,
    )?;
    assert!(names(&recovered).contains(&"shell") && !names(&recovered).contains(&"exec_command"));
    Ok(())
}

#[test]
fn openai_post_hook_restores_fallbacks_and_preserves_edits_end_to_end(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::tool_lens::{HostShell, LensId};
    use LensId::{OpenAi, OpenAiShell};
    let drop_stdin_edit_read: HookEdit = |_, tools| {
        tools.retain(|t| t.name != "write_stdin");
        if let Some(read) = tools.iter_mut().find(|t| t.name == "read") {
            read.description = Some("hook-edited-read".into());
        }
    };
    // 1. Half-terminal on openai@1 restores `shell`, preserves hook edit on `read`,
    //    keeps restored built-ins ahead of external tools, and syncs `final_vocab`.
    let (half, vocab) =
        openai_plan_tools(OpenAi, None, None, Some(drop_stdin_edit_read), false, true)?;
    let shell_pos = half.iter().position(|t| t.name == "shell").ok_or("shell")?;
    let ext_pos = half
        .iter()
        .position(|t| t.name == "ext_mcp_tool")
        .ok_or("ext")?;
    assert!(shell_pos < ext_pos && !half.iter().any(|t| t.name == "write_stdin"));
    assert_eq!(
        half.iter()
            .find(|t| t.name == "read")
            .and_then(|t| t.description.as_deref()),
        Some("hook-edited-read")
    );
    assert!(
        vocab.offers_canonical("shell")
            && vocab.offers_canonical("exec_command")
            && !vocab.offers_canonical("write_stdin")
    );
    // 2. Half-terminal on openai-shell@1 (POSIX) also restores read/glob/grep/list.
    if HostShell::current_default() == HostShell::PosixSh {
        let (shell_arm, _) = openai_plan_tools(
            OpenAiShell,
            None,
            None,
            Some(drop_stdin_edit_read),
            false,
            false,
        )?;
        assert!(["shell", "read", "glob", "grep", "list"]
            .iter()
            .all(|n| shell_arm.iter().any(|t| t.name == *n)));
    }
    // 3. Post-hook `apply_patch` judge-drop restores `edit`/`write`/`patch` + vocab.
    let (patch_rec, patch_vocab) = openai_plan_tools(
        LensId::OpenAi,
        None,
        None,
        Some(|_, tools| {
            if let Some(patch) = tools.iter_mut().find(|t| t.name == "apply_patch") {
                patch.description = Some(String::new());
            }
        }),
        false,
        false,
    )?;
    assert!(!patch_rec.iter().any(|t| t.name == "apply_patch"));
    for fallback in ["edit", "write", "patch"] {
        assert!(
            patch_rec.iter().any(|t| t.name == fallback) && patch_vocab.offers_canonical(fallback),
            "{fallback}"
        );
    }
    Ok(())
}

#[test]
fn openai_post_hook_blocks_escalation_intentional_removals_and_policy_bypass(
) -> Result<(), Box<dyn std::error::Error>> {
    use coding_request::provider_request::{openai_post_filter_drops, openai_replacement_presence};
    use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};
    use LensId::OpenAi;
    let drop_exec_keep_stdin: HookEdit = |_, tools| tools.retain(|t| t.name != "exec_command");
    let drop_exec_corrupt_stdin: HookEdit = |_, tools| {
        tools.retain(|t| t.name != "exec_command");
        if let Some(stdin) = tools.iter_mut().find(|t| t.name == "write_stdin") {
            stdin.description = Some(String::new());
        }
    };
    let drop_both_terminals: HookEdit = |_, tools| {
        tools.retain(|t| !matches!(t.name.as_str(), "exec_command" | "write_stdin"));
    };
    let drop_stdin_only: HookEdit = |_, tools| tools.retain(|t| t.name != "write_stdin");
    let posix = HostShell::current_default() == HostShell::PosixSh;
    for hook in [
        drop_exec_keep_stdin,
        drop_exec_corrupt_stdin,
        drop_both_terminals,
    ] {
        let (tools, vocab) = openai_plan_tools(OpenAi, None, None, Some(hook), false, false)?;
        assert_eq!(tools.iter().any(|t| t.name == "shell"), !posix);
        assert_eq!(vocab.offers_canonical("shell"), !posix);
    }
    // `text_only` suppression must never restore tools.
    let (text_tools, _) =
        openai_plan_tools(OpenAi, None, None, Some(drop_stdin_only), true, false)?;
    assert!(text_tools.is_empty());
    // Restricted agent withholding `shell` must never have `shell` restored by hook recovery.
    let (restricted, restricted_vocab) = openai_plan_tools(
        LensId::OpenAi,
        Some(&["read", "apply_patch", "exec_command", "write_stdin"]),
        None,
        Some(drop_stdin_only),
        false,
        false,
    )?;
    assert!(
        !restricted.iter().any(|t| t.name == "shell")
            && !restricted_vocab.offers_canonical("shell")
    );
    // Cross-platform explicit PosixSh check of the no-escalation guard on write_stdin judge-drop.
    let compiled = crate::tools::selection::compile_builtin_lens_for_pin(
        LensPin::new(LensId::OpenAi, LensVersion::V1, HostShell::PosixSh),
        ProtocolFamily::OpenAiResponses,
        false,
        None,
    )?;
    let stdin_only: Vec<_> = compiled
        .definitions()
        .iter()
        .filter(|d| d.name != "exec_command")
        .cloned()
        .collect();
    let after_judge: Vec<_> = stdin_only
        .iter()
        .filter(|d| d.name != "write_stdin")
        .cloned()
        .collect();
    assert!(!openai_post_filter_drops(
        &compiled,
        openai_replacement_presence(&compiled, &stdin_only),
        &after_judge,
        true,
    )
    .any());
    Ok(())
}
