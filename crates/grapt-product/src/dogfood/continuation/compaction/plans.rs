//! Warm and cold summary request construction.
//! Prefix-preserving retries.
//! Copyright 2025 OpenAI. SPDX-License-Identifier: Apache-2.0
//! Provided AS IS; see LICENSE-APACHE for the license and warranty disclaimer.
use super::retained::SummaryPlan;
use super::*;

impl ProductCompactor {
    fn with_manual_instructions(&self, text: &str) -> String {
        match &self.manual_instructions {
            Some(instructions) => {
                format!("{text}\n\nInstructions for this compaction:\n{instructions}")
            }
            None => text.to_owned(),
        }
    }

    /// Extend the last coding request with a summary task. Local calls have
    /// no executor during summaries. Hosted search would execute upstream,
    /// so a request that enables it needs a cold, tool-free summary.
    pub(super) fn warm_plan(
        &self,
    ) -> Result<Result<PlannedAttempt, SummaryPlan>, SummaryPlanError> {
        let Some(mut request) = self.admission_diagnosis.coding_request() else {
            return Ok(Err(SummaryPlan::ColdNoCodingRequest));
        };
        if let ProviderRequest::OpenAiResponses(grapt_provider::OpenAiResponsesRequest {
            web_search: Some(_),
            tool_choice,
            ..
        })
        | ProviderRequest::ChatGptCodex(grapt_provider::ChatGptCodexRequest {
            web_search: Some(_),
            tool_choice,
            ..
        }) = &request
        {
            if *tool_choice != Some(grapt_provider::ToolChoice::None) {
                return Ok(Err(SummaryPlan::ColdHostedToolOffered));
            }
        }
        let mut task = crate::dogfood::continuation::summarization::warm_task_item();
        if let CodexInputItem::Message(message) = &mut task {
            message.content = self.with_manual_instructions(&message.content);
        }
        let bound = || {
            grapt_provider::MaxOutputTokens::new(8192).ok_or(SummaryPlanError::InvalidOutputBound)
        };
        match &mut request {
            ProviderRequest::OpenAiResponses(request) => {
                request.input.push(task);
                request.max_output_tokens = Some(bound()?);
            }
            ProviderRequest::ChatGptCodex(request) => request.input.push(task),
            ProviderRequest::BedrockConverse(request) => {
                request.messages.push(task);
                request.tool_choice = Some(grapt_provider::ToolChoice::None);
                request.max_tokens = bound()?;
            }
            ProviderRequest::GoogleGemini(request) | ProviderRequest::VertexGemini(request) => {
                request.messages.push(task);
                request.tool_choice = Some(grapt_provider::ToolChoice::None);
                request.max_tokens = Some(bound()?);
            }
            ProviderRequest::CohereChat(request) => {
                request.messages.push(task);
                request.tool_choice = Some(grapt_provider::ToolChoice::None);
                request.max_tokens = Some(
                    self.targets
                        .output_bound(8192)
                        .map_err(SummaryPlanError::OutputBudgetUnavailable)?,
                );
            }
            ProviderRequest::OpenAiCompatible(request) | ProviderRequest::WatsonxChat(request) => {
                request.messages.push(task);
                request.tool_choice = Some(grapt_provider::ToolChoice::None);
                request.max_tokens = Some(
                    grapt_provider::request::MaxOutputTokens::new(8192)
                        .ok_or(SummaryPlanError::InvalidOutputBound)?,
                );
            }
            // tool_choice stays the coding request's: Anthropic documents a
            // changed tool_choice as invalidating cached message blocks. A tool
            // call is refused by the summary owner and counts as unusable.
            ProviderRequest::AnthropicMessages(request)
            | ProviderRequest::VertexAnthropic(request) => {
                request.messages.push(CodexInputItem::UserTurnStart);
                request.messages.push(task);
                request.max_tokens = grapt_provider::MaxOutputTokens::new(
                    self.targets
                        .anthropic_max_tokens()
                        .map_err(SummaryPlanError::AnthropicBudgetUnavailable)?
                        .value()
                        .min(8192),
                )
                .ok_or(SummaryPlanError::InvalidOutputBound)?;
                if let Some(grapt_provider::ThinkingConfig::Enabled { budget_tokens }) =
                    request.thinking
                {
                    if budget_tokens >= request.max_tokens.value() {
                        return Ok(Err(SummaryPlan::ColdWarmOverBudget));
                    }
                }
            }
        }
        self.bind_summary(request)
    }

    fn bind_summary(
        &self,
        request: ProviderRequest,
    ) -> Result<Result<PlannedAttempt, SummaryPlan>, SummaryPlanError> {
        let target = self
            .targets
            .issue()
            .map_err(SummaryPlanError::TargetUnavailable)?;
        let mut builder = PhysicalAttemptAuthoritySnapshot::builder();
        builder
            .model(target)
            .map_err(SummaryPlanError::InvalidAuthority)?;
        for visibility in crate::dogfood::production::tool_visibilities(request.tools())
            .map_err(SummaryPlanError::InvalidToolVisibility)?
        {
            builder
                .tool(visibility)
                .map_err(SummaryPlanError::InvalidAuthority)?;
        }
        // An already disabled hosted tool can stay in the request's prefix.
        if let Some(visibility) = crate::dogfood::production::hosted_visibility(&request) {
            if visibility
                .ok()
                .and_then(|visibility| builder.tool(visibility).ok())
                .is_none()
            {
                return Ok(Err(SummaryPlan::ColdHostedToolOffered));
            }
        }
        let authority = builder
            .build()
            .map_err(SummaryPlanError::InvalidAuthority)?;
        if authority.model().model_ref() != request.model() {
            return Ok(Err(SummaryPlan::ColdIssuedModelChanged));
        }
        Ok(Ok(PlannedAttempt {
            operation_mail: None,
            authority,
            request,
            context: None,
        }))
    }

    pub(super) fn plan(&self, text: &str) -> Result<PlannedAttempt, SummaryPlanError> {
        let target = self
            .targets
            .issue()
            .map_err(SummaryPlanError::TargetUnavailable)?;
        let mut builder = PhysicalAttemptAuthoritySnapshot::builder();
        builder
            .model(target)
            .map_err(SummaryPlanError::InvalidAuthority)?;
        let authority = builder
            .build()
            .map_err(SummaryPlanError::InvalidAuthority)?;
        let input = vec![
            CodexInputItem::Message(InputMessage {
                role: MessageRole::System,
                content: SUMMARY_INSTRUCTION.to_owned(),
            }),
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: self.with_manual_instructions(text),
            }),
        ];
        let request = self.cold_request(authority.model().model_ref().clone(), input)?;
        Ok(PlannedAttempt {
            operation_mail: None,
            authority,
            request,
            context: None,
        })
    }

    /// A cold summary request for the target's protocol family: the
    /// instruction and quoted history alone, with no tools.
    fn cold_request(
        &self,
        model: grapt_types::ModelRef,
        input: Vec<CodexInputItem>,
    ) -> Result<ProviderRequest, SummaryPlanError> {
        let cache_key = || {
            self.cache_affinity
                .as_ref()
                .map(|affinity| affinity.for_model(&model))
        };
        Ok(match self.targets.protocol_family() {
            ProtocolFamily::BedrockConverse => {
                ProviderRequest::BedrockConverse(grapt_provider::BedrockConverseRequest {
                    model,
                    messages: input,
                    max_tokens: grapt_provider::MaxOutputTokens::new(8192)
                        .ok_or(SummaryPlanError::InvalidOutputBound)?,
                    tools: Vec::new(),
                    tool_choice: None,
                })
            }
            ProtocolFamily::OpenAiResponses => {
                ProviderRequest::OpenAiResponses(grapt_provider::OpenAiResponsesRequest {
                    prompt_cache_key: cache_key(),
                    model,
                    input,
                    max_output_tokens: Some(
                        grapt_provider::MaxOutputTokens::new(8192)
                            .ok_or(SummaryPlanError::InvalidOutputBound)?,
                    ),
                    tools: Vec::new(),
                    web_search: None,
                    tool_choice: None,
                })
            }
            family @ (ProtocolFamily::AnthropicMessages | ProtocolFamily::VertexAnthropic) => {
                let max_tokens = grapt_provider::MaxOutputTokens::new(
                    self.targets
                        .anthropic_max_tokens()
                        .map_err(SummaryPlanError::AnthropicBudgetUnavailable)?
                        .value()
                        .min(8192),
                )
                .ok_or(SummaryPlanError::InvalidOutputBound)?;
                anthropic_summary_request(family, model, input, max_tokens)
            }
            ProtocolFamily::ChatGptCodex => {
                ProviderRequest::ChatGptCodex(grapt_provider::ChatGptCodexRequest {
                    prompt_cache_key: cache_key(),
                    model,
                    input,
                    tools: Vec::new(),
                    web_search: None,
                    tool_choice: None,
                    reasoning: self.targets.codex_reasoning(),
                    turn: grapt_provider::CodexTurn::for_session(self.continuation.session.clone()),
                })
            }
            ProtocolFamily::GoogleGemini => {
                ProviderRequest::GoogleGemini(grapt_provider::GoogleGeminiRequest {
                    model,
                    messages: input,
                    max_tokens: grapt_provider::MaxOutputTokens::new(8192),
                    tools: Vec::new(),
                    tool_choice: None,
                })
            }
            ProtocolFamily::CohereChat => {
                ProviderRequest::CohereChat(grapt_provider::CohereChatRequest {
                    model,
                    messages: input,
                    max_tokens: Some(
                        self.targets
                            .output_bound(8192)
                            .map_err(SummaryPlanError::OutputBudgetUnavailable)?,
                    ),
                    tools: Vec::new(),
                    tool_choice: None,
                })
            }
            ProtocolFamily::VertexGemini => {
                ProviderRequest::VertexGemini(grapt_provider::GoogleGeminiRequest {
                    model,
                    messages: input,
                    max_tokens: grapt_provider::MaxOutputTokens::new(8192),
                    tools: Vec::new(),
                    tool_choice: None,
                })
            }
            family @ (ProtocolFamily::OpenAiCompatible | ProtocolFamily::WatsonxChat) => {
                let routing_session = (family == ProtocolFamily::OpenAiCompatible)
                    .then(cache_key)
                    .flatten();
                compatible_summary_request(family, model, input, routing_session)?
            }
        })
    }
}

/// A cold Anthropic summary request: no thinking, cache or tools.
fn anthropic_summary_request(
    family: ProtocolFamily,
    model: grapt_types::ModelRef,
    input: Vec<CodexInputItem>,
    max_tokens: grapt_provider::MaxOutputTokens,
) -> ProviderRequest {
    let request = grapt_provider::AnthropicMessagesRequest {
        web_search: None,
        uncached_system_suffix: None,
        effort: grapt_provider::EffortPolicy::default(),
        instruction_mode: grapt_provider::AnthropicInstructionMode::CurrentPrefix,
        model,
        messages: input,
        max_tokens,
        thinking: None,
        prompt_cache: grapt_provider::AnthropicPromptCache::Off,
        tools: Vec::new(),
        tool_choice: None,
    };
    if family == ProtocolFamily::VertexAnthropic {
        ProviderRequest::VertexAnthropic(request)
    } else {
        ProviderRequest::AnthropicMessages(request)
    }
}

/// A cold OpenAI-compatible summary request: no cache, replay or tools.
fn compatible_summary_request(
    family: ProtocolFamily,
    model: grapt_types::ModelRef,
    input: Vec<CodexInputItem>,
    routing_session: Option<grapt_provider::PromptCacheKey>,
) -> Result<ProviderRequest, SummaryPlanError> {
    let request = grapt_provider::OpenAiCompatibleRequest {
        reasoning_replay: Default::default(),
        prompt_cache: grapt_provider::CompatiblePromptCache::Off,
        model,
        messages: input,
        max_tokens: Some(
            grapt_provider::request::MaxOutputTokens::new(8192)
                .ok_or(SummaryPlanError::InvalidOutputBound)?,
        ),
        tools: Vec::new(),
        tool_choice: None,
        routing_session,
    };
    Ok(if family == ProtocolFamily::WatsonxChat {
        ProviderRequest::WatsonxChat(request)
    } else {
        ProviderRequest::OpenAiCompatible(request)
    })
}

/// How many times a summary request that overflows the window is retried
/// with less of the oldest history.
pub(super) const MAX_OVERFLOW_TRIES: u32 = grapt_runtime::MAX_SUMMARY_CALLS;

impl ProductCompactor {
    /// The bytes of history a summary quote may hold: what admission's
    /// calibrated charge admits, less any manual instructions.
    pub(super) fn summary_history(&self, budget: u64) -> u64 {
        self.admission_diagnosis
            .summary_bytes(budget)
            .saturating_sub(
                self.manual_instructions
                    .as_ref()
                    .map_or(0, |text| text.len() as u64 + 128),
            )
    }

    /// The planned summary call: the quote, the warm or cold request that
    /// carries it, and which plan that was. The history is read and prepared
    /// once; a request that overflows the window is judged again with the
    /// same rows quoted less, the oldest exchanges dropped, up to four tries.
    pub(super) fn planned_summary(
        &mut self,
        id: &CompactionId,
        budget: u64,
        history: &mut u64,
        retry: Option<SummaryPreparation>,
    ) -> Result<(SummaryPreparation, PlannedAttempt, retained::SummaryPlan), CompactionFailure>
    {
        let overflow = |planned: &PlannedAttempt, warm: bool| {
            let overflow = if warm {
                self.admission_diagnosis
                    .warm_summary_overflow(&planned.request, budget)
            } else {
                self.admission_diagnosis
                    .summary_overflow(&planned.request, budget)
            };
            overflow.map_err(|failure| {
                CompactionFailure::failed_source(AccountingError::Summary(failure))
            })
        };
        // A refused warm request leaves the prepared quote available for a
        // cold request. The caller shrinks the quote after a context overflow.
        let (mut prepared, plan) = match retry {
            Some(prepared) => (prepared, retained::SummaryPlan::ColdWarmOverBudget),
            None => {
                // The quoted history fills what admission's calibrated charge
                // admits.
                let prepared = self
                    .continuation
                    .prepare_summary_within(&self.prompt, id, *history)
                    .map_err(super::summarization::PreparationError::into_failure)?;
                // The first call is cache-warm where it fits: the coding
                // request plus the summary task, so the provider's cached
                // prefix covers it, judged at its own size in admission's
                // count; when it does not fit, the cold request (the history
                // quoted as data) does. Rejecting a provider response does not
                // invalidate the coding prefix. The fallback still offers the
                // same tools, with effects withheld.
                let (warm, plan, why) =
                    match self.warm_plan().map_err(CompactionFailure::failed_source)? {
                        Ok(warm) => match overflow(&warm, true)? {
                            None => (Some(warm), retained::SummaryPlan::Warm, String::new()),
                            Some(why) => (
                                None,
                                retained::SummaryPlan::ColdWarmOverBudget,
                                format!(" (the warm request's {why})"),
                            ),
                        },
                        Err(plan) => (None, plan, String::new()),
                    };
                crate::diagnostics::report(format!(
                    "session {}: compaction {id}: path: se-summary; summary plan: {}{why}",
                    self.continuation.session,
                    plan.name()
                ));
                if let Some(warm) = warm {
                    return Ok((prepared, warm, plan));
                }
                (prepared, plan)
            }
        };
        let mut shrinks = 0;
        loop {
            let cold = self
                .plan(&prepared.text)
                .map_err(CompactionFailure::failed_source)?;
            let Some(why) = overflow(&cold, false)? else {
                return Ok((prepared, cold, plan));
            };
            *history -= *history / 8;
            let quoted = shrinks < MAX_OVERFLOW_TRIES
                && prepared
                    .requote(usize::try_from(*history).unwrap_or(usize::MAX))
                    .map_err(CompactionFailure::failed_source)?;
            if !quoted {
                self.failure_cause = Some(Cause::Context);
                return Err(CompactionFailure::NoProgress {
                    reason: format!(
                        "summary request plus output reserve exceeds context budget ({why})"
                    ),
                });
            }
            shrinks += 1;
            crate::diagnostics::report(format!(
                "session {}: compaction {id}: the summary request overflowed ({why}); dropping the oldest history, try {shrinks} of {MAX_OVERFLOW_TRIES}",
                self.continuation.session
            ));
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum SummaryPlanError {
    #[error("summary output token bound invalid")]
    InvalidOutputBound,
    #[error("{0}")]
    InvalidAuthority(#[source] grapt_config::policy::PolicyError),
    #[error("{:?}", .0.to_string())]
    InvalidToolVisibility(#[source] crate::dogfood::production::ToolVisibilityError),
    #[error("{0}")]
    TargetUnavailable(#[source] crate::dogfood::production::TargetError),
    #[error("{0}")]
    OutputBudgetUnavailable(#[source] crate::dogfood::production::OutputLimitError),
    #[error("{0}")]
    AnthropicBudgetUnavailable(#[source] crate::dogfood::production::OutputLimitError),
}

#[cfg(test)]
impl From<SummaryPlanError> for String {
    fn from(error: SummaryPlanError) -> Self {
        error.to_string()
    }
}
