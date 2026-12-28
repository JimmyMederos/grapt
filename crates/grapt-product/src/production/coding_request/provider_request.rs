//! Shape a prepared coding input into the request its protocol family sends.
use super::*;

use crate::continuation::admission::OUTPUT_RESERVE;

/// A fully prepared input and the choices its wire request carries.
pub(super) struct Shaped<'a> {
    pub(super) target: &'a ResolvedModelTarget,
    pub(super) input: Vec<grapt_provider::CodexInputItem>,
    pub(super) tools: Vec<grapt_provider::ToolDefinition>,
    pub(super) web_search: Option<grapt_provider::WebSearchSpec>,
    pub(super) instructions: Option<&'a crate::instructions::PreparedInstructions>,
    pub(super) epochs: bool,
    pub(super) force_reasoning_content: bool,
    pub(super) preserved_prefix_items: Option<usize>,
}

/// Convert a tracked `preserved_prefix_last` index into a bounded item count.
pub(super) fn preserved_prefix_items(
    provenance: &crate::context_projection::Provenance,
    input_len: usize,
) -> Option<usize> {
    provenance
        .preserved_prefix_last
        .map(|last| last + 1)
        .filter(|count| *count <= input_len)
}

/// Leave out the definitions the provider cannot carry, naming each with its
/// reason. The eligibility owner judges; this names the result for the notice.
pub(super) fn judge_definitions(
    tools: Vec<grapt_provider::ToolDefinition>,
    excluded: &mut Vec<(String, &'static str)>,
) -> Vec<grapt_provider::ToolDefinition> {
    let (kept, left_out) = grapt_provider::tool_eligibility::admissible(tools);
    excluded.extend(
        left_out
            .into_iter()
            .map(|(name, reason)| (name, reason.as_str())),
    );
    kept
}

fn refusal(detail: impl ToString) -> PlanRefusal {
    PlanRefusal::new(detail.to_string(), None)
}

impl ProductPlan {
    /// Bind the active model target and context window on durable continuation
    /// state before planning history or judging compaction.
    pub(super) fn bind_durable_target(&self, target: &ResolvedModelTarget) {
        if let PlanContext::Durable(continuation) = &self.context {
            continuation.select_target_with_effort(
                target,
                self.route.family,
                self.route.targets.effort_policy(),
            );
            continuation.select_context_tokens(self.route.targets.context_tokens());
        }
    }

    /// A compaction ends this epoch, so the request it leaves is sized with
    /// what the next one takes: a longer prefix, recorded here, or an update
    /// after the baseline, returned for the overlay.
    pub(super) fn record_next_epoch<'a>(
        &self,
        instructions: Option<&'a crate::instructions::PreparedInstructions>,
        epochs: bool,
    ) -> &'a [grapt_provider::CodexInputItem] {
        let (update, growth) =
            instructions.map_or((&[][..], &[][..]), |prepared| prepared.next_epoch(epochs));
        let diagnosis = &self.admission.diagnosis;
        diagnosis.record_prefix_growth(growth.to_vec());
        update
    }

    /// The post-compaction instructions, tools, and overlay this plan carries,
    /// kept before any history is read: a plan refused before its request is
    /// built (as a structural bound refuses one) still judges `/compact`
    /// against the current baseline compaction promotes, never an older epoch
    /// or an empty overlay.
    pub(super) fn record_envelope(
        &self,
        target: &ResolvedModelTarget,
        instructions: Option<&crate::instructions::PreparedInstructions>,
        tools: &[grapt_provider::ToolDefinition],
        web_search: &Option<grapt_provider::WebSearchSpec>,
        force_reasoning_content: bool,
        epoch_update: &[grapt_provider::CodexInputItem],
    ) {
        let mut input = self.instruction_prefix(instructions, false);
        if let Some(prepared) = instructions {
            input.extend(prepared.notices.iter().cloned());
        }
        let start = input.len();
        let mut overlay = epoch_update.to_vec();
        if let Some(kind) = self.output_continuation.cue() {
            output_continuation::append(&mut overlay, kind);
        }
        if let Some(reason) = self
            .lifecycle
            .as_ref()
            .and_then(crate::hooks::LifecyclePlan::stop_continuation_cue)
        {
            overlay.push(grapt_extensions::hooks::plan::stop_continuation_item(
                reason,
            ));
        }
        if let Some(hooks) = &self.lifecycle {
            if let Ok(note) = hooks.request_context() {
                overlay.extend(note);
            }
        }
        let shaped = Shaped {
            target,
            input,
            tools: tools.to_vec(),
            web_search: web_search.clone(),
            instructions,
            epochs: false,
            force_reasoning_content,
            preserved_prefix_items: None,
        };
        // Without it that `/compact` keeps its history instead.
        if let Ok(mut request) = self.provider_request(shaped) {
            if let ProviderRequest::AnthropicMessages(anthropic)
            | ProviderRequest::VertexAnthropic(anthropic) = &mut request
            {
                anthropic.uncached_system_suffix = instructions
                    .and_then(|value| value.current_session_context())
                    .map(str::to_owned);
            }
            self.admission
                .diagnosis
                .record_envelope(request, start, overlay);
        }
    }

    #[cfg(test)]
    pub(in crate::production) fn test_provider_request_with_reasoning(
        &self,
        target: &ResolvedModelTarget,
        force_reasoning_content: bool,
    ) -> Result<ProviderRequest, PlanRefusal> {
        self.provider_request(Shaped {
            target,
            input: Vec::new(),
            tools: Vec::new(),
            web_search: None,
            instructions: None,
            epochs: false,
            force_reasoning_content,
            preserved_prefix_items: None,
        })
    }

    pub(super) fn provider_request(
        &self,
        shaped: Shaped<'_>,
    ) -> Result<ProviderRequest, PlanRefusal> {
        let model = shaped.target.model_ref().clone();
        let cache_key = || self.cache_affinity.for_model(shaped.target.model_ref());
        let (input, tools) = (shaped.input, shaped.tools);
        // A small window keeps most of itself for input: the reserve is at
        // most a quarter of a known window (8,000 of 32,000). A fixed 16,384
        // left a 32K model under 12K tokens of input once headroom was taken.
        let reserve_tokens = self
            .route
            .targets
            .context_tokens()
            .and_then(|window| u32::try_from(window / 4).ok())
            .map_or(OUTPUT_RESERVE, |quarter| OUTPUT_RESERVE.min(quarter.max(1)));
        let catalog_bound = || self.catalog_output_bound(reserve_tokens);
        Ok(match self.route.family {
            ProtocolFamily::BedrockConverse => {
                self.bedrock_request(model, input, tools, reserve_tokens)?
            }
            ProtocolFamily::OpenAiResponses => {
                ProviderRequest::OpenAiResponses(grapt_provider::OpenAiResponsesRequest {
                    model,
                    input,
                    prompt_cache_key: Some(cache_key()),
                    max_output_tokens: catalog_bound(),
                    tools,
                    web_search: shaped.web_search,
                    tool_choice: Some(ToolChoice::Auto),
                })
            }
            family @ (ProtocolFamily::AnthropicMessages | ProtocolFamily::VertexAnthropic) => {
                let request = self.anthropic_request(
                    model,
                    input,
                    tools,
                    shaped.instructions,
                    shaped.epochs,
                    shaped.preserved_prefix_items,
                )?;
                if family == ProtocolFamily::VertexAnthropic {
                    ProviderRequest::VertexAnthropic(request)
                } else {
                    ProviderRequest::AnthropicMessages(request)
                }
            }
            ProtocolFamily::ChatGptCodex => ProviderRequest::ChatGptCodex(ChatGptCodexRequest {
                model,
                input,
                prompt_cache_key: Some(cache_key()),
                tools,
                web_search: shaped.web_search,
                tool_choice: Some(ToolChoice::Auto),
                reasoning: self.route.targets.codex_reasoning(),
                turn: self.codex_turn.clone(),
            }),
            ProtocolFamily::GoogleGemini => {
                ProviderRequest::GoogleGemini(gemini_request(model, input, tools, catalog_bound()))
            }
            ProtocolFamily::CohereChat => {
                ProviderRequest::CohereChat(grapt_provider::CohereChatRequest {
                    model,
                    messages: input,
                    max_tokens: Some(
                        self.route
                            .targets
                            .output_bound(reserve_tokens)
                            .map_err(refusal)?,
                    ),
                    tools,
                    tool_choice: Some(ToolChoice::Auto),
                })
            }
            ProtocolFamily::VertexGemini => {
                ProviderRequest::VertexGemini(gemini_request(model, input, tools, catalog_bound()))
            }
            family @ (ProtocolFamily::OpenAiCompatible | ProtocolFamily::WatsonxChat) => {
                let max_tokens = self.compatible_output_bound(family, reserve_tokens)?;
                let reasoning_replay = if family == ProtocolFamily::OpenAiCompatible
                    && shaped.force_reasoning_content
                {
                    grapt_provider::CompatibleReasoningReplay::ReasoningContent
                } else {
                    self.route.targets.compatible_reasoning_replay()
                };
                let request = grapt_provider::OpenAiCompatibleRequest {
                    reasoning_replay,
                    prompt_cache: compatible_prompt_cache(&model),
                    model,
                    messages: input,
                    max_tokens,
                    tools,
                    tool_choice: Some(ToolChoice::Auto),
                    routing_session: (family == ProtocolFamily::OpenAiCompatible).then(cache_key),
                };
                if family == ProtocolFamily::WatsonxChat {
                    ProviderRequest::WatsonxChat(request)
                } else {
                    ProviderRequest::OpenAiCompatible(request)
                }
            }
        })
    }

    fn compatible_output_bound(
        &self,
        family: ProtocolFamily,
        reserve_tokens: u32,
    ) -> Result<Option<grapt_provider::MaxOutputTokens>, PlanRefusal> {
        if family == ProtocolFamily::WatsonxChat {
            return Ok(self.catalog_output_bound(reserve_tokens));
        }
        if self.route.targets.compatible_output_is_server_bounded() {
            // Bound self-hosted generation when the context window is known so
            // local reasoning models hit clean length recovery instead of
            // spinning unboundedly; keep None when unknown.
            let limit = match self.route.targets.model_output_limit() {
                Ok(bound) => Some(bound.value()),
                Err(OutputLimitError::MissingModel | OutputLimitError::MissingLimit) => None,
                Err(error) => return Err(refusal(error)),
            };
            return Ok(
                self_hosted_compatible_bound(limit, self.route.targets.context_tokens())
                    .and_then(grapt_provider::MaxOutputTokens::new),
            );
        }
        Ok(Some(
            self.route
                .targets
                .output_bound(OUTPUT_RESERVE)
                .map_err(refusal)?,
        ))
    }

    // The bound follows the catalog's per-model output ceiling, which reasoning
    // tokens share, capped at a quarter of the context window. Context admission
    // reserves the request's bound in full (`admission::output_reserve`), so the
    // quarter-window cap ensures at least three-quarters of the window remain
    // for input plus headroom.
    fn catalog_output_bound(&self, reserve_tokens: u32) -> Option<grapt_provider::MaxOutputTokens> {
        let limit = self
            .route
            .targets
            .model_output_limit()
            .ok()
            .map(|bound| bound.value());
        let bound =
            catalog_generation_bound(limit, self.route.targets.context_tokens(), reserve_tokens);
        grapt_provider::MaxOutputTokens::new(bound)
    }

    /// Bedrock requires an output bound, so a model without a catalog ceiling is
    /// refused; a known ceiling is capped at a quarter of the context window.
    fn bedrock_request(
        &self,
        model: grapt_types::ModelRef,
        messages: Vec<grapt_provider::CodexInputItem>,
        tools: Vec<grapt_provider::ToolDefinition>,
        reserve_tokens: u32,
    ) -> Result<ProviderRequest, PlanRefusal> {
        let limit = self.route.targets.anthropic_max_tokens().map_err(refusal)?;
        let bound = catalog_generation_bound(
            Some(limit.value()),
            self.route.targets.context_tokens(),
            reserve_tokens,
        );
        let max_tokens = grapt_provider::MaxOutputTokens::new(bound)
            .ok_or_else(|| refusal("Bedrock output bound is invalid"))?;
        Ok(ProviderRequest::BedrockConverse(
            grapt_provider::BedrockConverseRequest {
                model,
                messages,
                max_tokens,
                tools,
                tool_choice: Some(ToolChoice::Auto),
            },
        ))
    }

    fn anthropic_request(
        &self,
        model: grapt_types::ModelRef,
        messages: Vec<grapt_provider::CodexInputItem>,
        tools: Vec<grapt_provider::ToolDefinition>,
        instructions: Option<&crate::instructions::PreparedInstructions>,
        epochs: bool,
        preserved_prefix_items: Option<usize>,
    ) -> Result<grapt_provider::AnthropicMessagesRequest, PlanRefusal> {
        let max_tokens = self.route.targets.anthropic_max_tokens().map_err(refusal)?;
        let thinking = thinking::bounded(self.route.targets.anthropic_thinking(), max_tokens)
            .map_err(refusal)?;
        let prompt_cache = match preserved_prefix_items.filter(|count| *count > 0) {
            Some(prefix_items) => grapt_provider::AnthropicPromptCache::StablePrefixWithAnchor {
                conversation: self.conversation_cache,
                prefix_items,
            },
            None => grapt_provider::AnthropicPromptCache::StablePrefix {
                conversation: self.conversation_cache,
            },
        };
        Ok(grapt_provider::AnthropicMessagesRequest {
            web_search: None,
            uncached_system_suffix: instructions
                .and_then(|value| value.session_context())
                .map(str::to_owned),
            effort: self.route.targets.effort_policy(),
            model,
            messages,
            max_tokens,
            instruction_mode: if epochs {
                grapt_provider::AnthropicInstructionMode::Epochs
            } else {
                grapt_provider::AnthropicInstructionMode::CurrentPrefix
            },
            thinking,
            prompt_cache,
            tools,
            tool_choice: Some(ToolChoice::Auto),
        })
    }
}

fn gemini_request(
    model: grapt_types::ModelRef,
    messages: Vec<grapt_provider::CodexInputItem>,
    tools: Vec<grapt_provider::ToolDefinition>,
    max_tokens: Option<grapt_provider::MaxOutputTokens>,
) -> grapt_provider::GoogleGeminiRequest {
    grapt_provider::GoogleGeminiRequest {
        model,
        messages,
        max_tokens,
        tools,
        tool_choice: Some(ToolChoice::Auto),
    }
}

/// Generation bound from the catalog: the model's advertised output ceiling
/// capped at a quarter of the context window. Without a known ceiling or window
/// the admission reserve (`fallback`) is used, never a guessed larger bound and
/// never more than a known ceiling.
pub(in crate::production) fn catalog_generation_bound(
    model_limit: Option<u32>,
    window: Option<u64>,
    fallback: u32,
) -> u32 {
    let Some(limit) = model_limit.filter(|limit| *limit > 0) else {
        return fallback;
    };
    let Some(quarter) = window
        .map(|window| (window / 4).min(u64::from(u32::MAX)) as u32)
        .filter(|quarter| *quarter >= 1)
    else {
        return limit.min(fallback);
    };
    limit.min(quarter)
}

/// Per-call output ceiling for self-hosted OpenAI-compatible servers (vLLM,
/// Ollama, LM Studio, local HTTP) when the context window is known.
pub(in crate::production) const SELF_HOSTED_MAX_OUTPUT_TOKENS: u32 = 32_768;

/// Generation bound for a self-hosted compatible server: cap a single response
/// at `SELF_HOSTED_MAX_OUTPUT_TOKENS` (32,768), at a quarter of the advertised
/// context window, and at any advertised model output limit. When the window
/// is unknown, return `None` so small-context local servers are never rejected
/// by a guessed bound.
pub(in crate::production) fn self_hosted_compatible_bound(
    model_limit: Option<u32>,
    window: Option<u64>,
) -> Option<u32> {
    let quarter = window
        .map(|window| (window / 4).min(u64::from(u32::MAX)) as u32)
        .filter(|quarter| *quarter >= 1)?;
    let bound = SELF_HOSTED_MAX_OUTPUT_TOKENS.min(quarter);
    Some(match model_limit.filter(|limit| *limit > 0) {
        Some(limit) => bound.min(limit),
        None => bound,
    })
}

/// The oracle's rule for which models get explicit cache breakpoints
/// (`ProviderTransform`): an Anthropic provider, or a model whose id names
/// Anthropic or Claude, as OpenRouter's `anthropic/claude-*` ids do.
pub(in crate::production) fn compatible_prompt_cache(
    model: &grapt_types::ModelRef,
) -> grapt_provider::CompatiblePromptCache {
    let id = model.model().as_str();
    if model.provider().as_str() == "anthropic" || id.contains("anthropic") || id.contains("claude")
    {
        grapt_provider::CompatiblePromptCache::AnthropicBreakpoints
    } else {
        grapt_provider::CompatiblePromptCache::Off
    }
}
