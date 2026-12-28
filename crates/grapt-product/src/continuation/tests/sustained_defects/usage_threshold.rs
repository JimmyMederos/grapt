//! Reported context ceiling across schema refreshes and compaction.
use super::*;

/// Build the coding plan whose compaction ceiling this scenario exercises.
fn threshold_plan(
    fixture: &Fixture,
    family: grapt_provider::ProtocolFamily,
    limit: Option<u64>,
    auto: bool,
    slot: &admission::DiagnosisSlot,
) -> Result<crate::production::ProductPlan, String> {
    let targets = crate::production::tests::projection_targets_with_window(family, 1_000_000)?;
    let first_target = targets.issue().map_err(|error| error.to_string())?;
    Ok(crate::production::ProductPlan::new(
        crate::production::PlanRoute {
            family,
            first_target: Some(first_target),
            targets,
        },
        "use the tool".into(),
        grapt_provider::PromptCacheKey::for_session(&fixture.session)
            .map_err(|error| error.to_string())?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        fixture.continuation(fixture.input.clone())?,
        StepNumber::new(1).ok_or("step")?,
    )
    .with_admission_diagnosis(slot.clone())
    .with_compaction(grapt_extensions::compaction_config::CompactionSettings {
        auto,
        model_auto_compact_token_limit: limit,
        server_side: Some(false),
        ..Default::default()
    }))
}

/// Plan the next attempt at `step` under history `generation`.
fn plan_step(
    plan: &mut crate::production::ProductPlan,
    step: u32,
    generation: u64,
) -> Result<grapt_runtime::PlannedAttempt, String> {
    plan.plan(
        StepNumber::new(step).ok_or("step")?,
        1,
        grapt_runtime::HistoryGeneration::new(generation),
    )
    .map_err(|error| error.detail)
}

/// Refresh the first tool schema actually sent to admission.
fn refresh_first_tool_schema(request: &mut grapt_provider::ProviderRequest) -> Result<(), String> {
    let tools = match request {
        grapt_provider::ProviderRequest::ChatGptCodex(request) => &mut request.tools,
        grapt_provider::ProviderRequest::OpenAiResponses(request) => &mut request.tools,
        grapt_provider::ProviderRequest::AnthropicMessages(request)
        | grapt_provider::ProviderRequest::VertexAnthropic(request) => &mut request.tools,
        grapt_provider::ProviderRequest::BedrockConverse(request) => &mut request.tools,
        grapt_provider::ProviderRequest::OpenAiCompatible(request)
        | grapt_provider::ProviderRequest::WatsonxChat(request) => &mut request.tools,
        grapt_provider::ProviderRequest::GoogleGemini(request)
        | grapt_provider::ProviderRequest::VertexGemini(request) => &mut request.tools,
        grapt_provider::ProviderRequest::CohereChat(request) => &mut request.tools,
    };
    tools
        .first_mut()
        .ok_or("fixture has no tools to refresh")?
        .input_schema = r#"{"type":"object","properties":{"refreshed":{"type":"boolean"}}}"#.into();
    Ok(())
}

#[tokio::test]
async fn provider_reported_context_compacts_at_ninety_percent_before_the_next_call(
) -> Result<(), String> {
    use grapt_provider::ProtocolFamily;
    for family in [
        ProtocolFamily::ChatGptCodex,
        ProtocolFamily::OpenAiResponses,
        ProtocolFamily::AnthropicMessages,
        ProtocolFamily::OpenAiCompatible,
    ] {
        for (limit, output, compact) in [
            (None, 49_999, false),
            (None, 50_000, true),
            (Some(850_000), 0, true),
            (Some(950_000), 50_000, true),
        ] {
            for auto in [true, false] {
                // `auto: false` turns the proactive ceiling off.
                let compact = compact && auto;
                let fixture = seeded(&format!("early-compact-{family:?}-{output}"))?;
                fixture.record_exchange().await?;
                let slot = admission::DiagnosisSlot::default();
                let mut plan = threshold_plan(&fixture, family, limit, auto, &slot)?;
                let first = plan_step(&mut plan, 2, 1)?;
                assert_eq!(plan.context_admission(&first), Ok(None));
                let attempt = usage_step_output(&fixture, 2, 850_000, output).await?;
                plan.admitted(&attempt);
                assert_eq!(
                    fixture
                        .continuation(fixture.input.clone())?
                        .confirmed_usage(&attempt)
                        .map_err(|error| error.to_string())?
                        .context,
                    Some(850_000 + output)
                );
                let mut next = plan_step(&mut plan, 3, 1)?;
                // Refresh the actual schema sent to admission, preserving target
                // and committed context. The old prefix digest must change.
                refresh_first_tool_schema(&mut next.request)?;
                assert_ne!(
                    grapt_provider::prefix_digest(&first.request, 0),
                    grapt_provider::prefix_digest(&next.request, 0)
                );
                assert_eq!(first.context, next.context);
                assert_eq!(
                    plan.context_admission(&next),
                    Ok(compact.then_some(grapt_types::CompactionTrigger::PolicyThreshold)),
                    "{family:?}: use the earlier configured limit or 90% of the context window",
                );
                // The normal trigger leaves room for the provider compaction call.
                assert_eq!(slot.retain_fitting_request(1_000_000), Ok(()));
                slot.record_tokens(1_000_001, Some(850_000));
                assert_eq!(slot.retain_fitting_request(1_000_000), Ok(()));
                assert_eq!(slot.coding_request(), Some(first.request));
                if compact {
                    assert_eq!(slot.policy_request_fits(), Some(true));
                    slot.defer_policy(StepNumber::new(3).ok_or("step")?);
                    let deferred = plan_step(&mut plan, 3, 2)?;
                    assert_eq!(plan.context_admission(&deferred), Ok(None));
                    let later = plan_step(&mut plan, 4, 3)?;
                    assert_eq!(
                        plan.context_admission(&later),
                        Ok(Some(grapt_types::CompactionTrigger::PolicyThreshold))
                    );
                    stage_cut_at_head(&fixture, "reported-context-replaced")?;
                    let rebuilt = plan_step(&mut plan, 4, 4)?;
                    assert_eq!(
                        plan.context_admission(&rebuilt),
                        Ok(None),
                        "compacted context reused old usage"
                    );
                }
            }
        }
    }
    Ok(())
}
