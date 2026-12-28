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
        budget: u64,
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
        let mut task = crate::continuation::summarization::warm_task_item();
        if let CodexInputItem::Message(message) = &mut task {
            message.content = self.with_manual_instructions(&message.content);
        }
        let output_limit = super::admission::summary_output_reserve(budget);
        let bound = || {
            grapt_provider::MaxOutputTokens::new(output_limit)
                .ok_or(SummaryPlanError::InvalidOutputBound)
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
                        .output_bound(output_limit)
                        .map_err(SummaryPlanError::OutputBudgetUnavailable)?,
                );
            }
            ProviderRequest::OpenAiCompatible(request) | ProviderRequest::WatsonxChat(request) => {
                request.messages.push(task);
                request.tool_choice = Some(grapt_provider::ToolChoice::None);
                request.max_tokens = Some(bound()?);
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
                        .min(output_limit),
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
        for visibility in crate::target_authority::tool_visibilities(request.tools())
            .map_err(SummaryPlanError::InvalidToolVisibility)?
        {
            builder
                .tool(visibility)
                .map_err(SummaryPlanError::InvalidAuthority)?;
        }
        // An already disabled hosted tool can stay in the request's prefix.
        if let Some(visibility) = crate::target_authority::hosted_visibility(&request) {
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

    pub(super) fn plan(&self, text: &str, budget: u64) -> Result<PlannedAttempt, SummaryPlanError> {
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
        let request = self.cold_request(authority.model().model_ref().clone(), input, budget)?;
        Ok(PlannedAttempt {
            operation_mail: None,
            authority,
            request,
            context: None,
        })
    }

    /// A cold summary request for the target's protocol family: the
    /// instruction and quoted history alone, with no tools.
    pub(super) fn cold_request(
        &self,
        model: grapt_types::ModelRef,
        input: Vec<CodexInputItem>,
        budget: u64,
    ) -> Result<ProviderRequest, SummaryPlanError> {
        let output_limit = super::admission::summary_output_reserve(budget);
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
                    max_tokens: grapt_provider::MaxOutputTokens::new(output_limit)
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
                        grapt_provider::MaxOutputTokens::new(output_limit)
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
                        .min(output_limit),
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
                    max_tokens: grapt_provider::MaxOutputTokens::new(output_limit),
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
                            .output_bound(output_limit)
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
                    max_tokens: grapt_provider::MaxOutputTokens::new(output_limit),
                    tools: Vec::new(),
                    tool_choice: None,
                })
            }
            family @ (ProtocolFamily::OpenAiCompatible | ProtocolFamily::WatsonxChat) => {
                let routing_session = (family == ProtocolFamily::OpenAiCompatible)
                    .then(cache_key)
                    .flatten();
                compatible_summary_request(family, model, input, routing_session, output_limit)?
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
    output_limit: u32,
) -> Result<ProviderRequest, SummaryPlanError> {
    let request = grapt_provider::OpenAiCompatibleRequest {
        reasoning_replay: Default::default(),
        prompt_cache: grapt_provider::CompatiblePromptCache::Off,
        model,
        messages: input,
        max_tokens: Some(
            grapt_provider::request::MaxOutputTokens::new(output_limit)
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

    pub(super) fn wire_bytes(&self, request: &ProviderRequest) -> Result<u64, CompactionFailure> {
        self.admission_diagnosis
            .request_encoding()
            .unwrap_or_else(|| self.targets.request_encoding())
            .wire_bytes(request)
            .map_err(CompactionFailure::failed_source)
    }

    /// The planned summary call: the quote, the warm or cold request that
    /// carries it, and which plan that was. The history is read and prepared
    /// once; a request that overflows the window is judged again with the
    /// same rows quoted less, dropping the oldest exchanges.
    pub(super) fn planned_summary(
        &mut self,
        id: &CompactionId,
        budget: u64,
        history: u64,
        retry: Option<SummaryPreparation>,
    ) -> Result<PlannedSummary, summary_call::SummaryFailure> {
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
        // cold request. A size refusal bounds the next encoded body.
        let (mut prepared, plan) = match retry {
            Some(prepared) => (prepared, retained::SummaryPlan::ColdWarmOverBudget),
            None => {
                // The quoted history fills what admission's calibrated charge
                // admits.
                let prepared = self
                    .continuation
                    .prepare_summary_within(&self.prompt, id, history)
                    .map_err(summary_call::SummaryFailure::preparation)?;
                // The first call is cache-warm where it fits: the coding
                // request plus the summary task, so the provider's cached
                // prefix covers it, judged at its own size in admission's
                // count; when it does not fit, the cold request (the history
                // quoted as data) does. Rejecting a provider response does not
                // invalidate the coding prefix. The fallback still offers the
                // same tools, with effects withheld.
                // The coding request plus a summary task is larger than the
                // provider compaction refused for its size, so it goes cold.
                let warm = match self.size_ceiling {
                    Some(_) => Err(retained::SummaryPlan::ColdWarmOverBudget),
                    None => self
                        .warm_plan(budget)
                        .map_err(CompactionFailure::failed_source)?,
                };
                let (warm, plan, why) = match warm {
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
                    return Ok(PlannedSummary {
                        sent_bytes: self.wire_bytes(&warm.request)?,
                        planned: warm,
                        prepared,
                        plan,
                    });
                }
                (prepared, plan)
            }
        };
        // Prepare at the full admission budget so the cut can cover the
        // newest exchange even when mandatory framing exceeds half a refusal.
        // Search locally. An absent quote needs more room, while an encoded
        // overflow needs less. Neither probe spends a provider attempt.
        let mut bounds = QuoteBounds::new(history, self.size_ceiling);
        let mut why = "the required summary framing does not fit".to_owned();
        while let Some(bytes) = bounds.next() {
            if (self.size_ceiling.is_some() || bytes != history)
                && !prepared
                    .requote(usize::try_from(bytes).unwrap_or(usize::MAX))
                    .map_err(CompactionFailure::failed_source)?
            {
                bounds.minimum = bytes + 1;
                continue;
            }
            let cold = self
                .plan(&prepared.text, budget)
                .map_err(CompactionFailure::failed_source)?;
            if let Some(reason) = overflow(&cold, false)? {
                why = reason;
            } else {
                let sent_bytes = self.wire_bytes(&cold.request)?;
                match self.size_ceiling {
                    Some(refused) if sent_bytes >= refused => {
                        why = format!("the encoded request is {sent_bytes} bytes and the provider refused {refused} bytes");
                    }
                    _ => {
                        return Ok(PlannedSummary {
                            prepared,
                            planned: cold,
                            plan,
                            sent_bytes,
                        })
                    }
                }
            }
            bounds.maximum = bytes - 1;
        }
        self.failure_cause = Some(Cause::Context);
        Err(summary_call::SummaryFailure::overflow(unfitting_summary(
            self.size_ceiling.is_some(),
            &why,
        )))
    }

    /// Whether the durable tail `[prepared.selection.from, ∞)` beside the
    /// rebuilt prefix, verified evidence, provider replays, and re-included
    /// current input exceeds any structural continuation bound (text bytes,
    /// image bytes, image count, or item/row caps).
    pub(in crate::continuation) fn rebuilt_tail_exceeds_structural_bound(
        &self,
        prepared: &SummaryPreparation,
        replays: &[grapt_provider::ProviderReplay],
        evidence: Option<&VerifiedEvidenceSnapshot>,
    ) -> Result<bool, structural::StructuralReadError> {
        use grapt_engine::continuation::rows::{context_item_sizes, ContextBytes};
        let mut bytes = prepared
            .preserved_prefix
            .iter()
            .chain(prepared.prefix.iter())
            .map(context_item_sizes)
            .fold(ContextBytes::default(), ContextBytes::saturating_add);
        if let Some(snapshot) = evidence {
            bytes = bytes.saturating_add(context_item_sizes(&snapshot.as_input_item()));
        }
        for replay in replays {
            bytes.text = bytes.text.saturating_add(replay.byte_len());
        }
        let boundary_start = usize::from(
            grapt_engine::continuation::prefix_preservation::boundary_needs_response_start(
                !prepared.preserved_prefix.is_empty(),
                &prepared.prefix,
                false,
            ),
        );
        let base_items = prepared
            .preserved_prefix
            .len()
            .saturating_add(prepared.prefix.len())
            .saturating_add(replays.len())
            .saturating_add(usize::from(evidence.is_some()))
            .saturating_add(boundary_start);
        let from = grapt_types::EventSeq::new(prepared.selection.from);
        let preserved_until = (!prepared.preserved_prefix.is_empty())
            .then_some(prepared.selection.preserved_prefix_until)
            .flatten();
        self.continuation.read_projection(move |reader| {
            let mut overhead = structural::StructuralOverhead {
                bytes,
                items: base_items,
            };
            let current = reader
                .inbox
                .promoted_input(&reader.continuation.session, &reader.continuation.input)
                .map_err(structural::StructuralReadError::UnreadableInput)?;
            let covered_by_preserved = preserved_until.is_some_and(|until| current.seq < until);
            if current.seq < from.value() && !covered_by_preserved {
                overhead.items = overhead.items.saturating_add(1);
                overhead.bytes.text = overhead.bytes.text.saturating_add(current.text.len());
                if let Ok(refs) =
                    grapt_session::inbox::user_image_references(current.metadata.as_ref())
                {
                    overhead.bytes.image_count =
                        overhead.bytes.image_count.saturating_add(refs.len());
                    for reference in refs {
                        let declared = usize::try_from(reference.length())
                            .unwrap_or(usize::MAX)
                            .min(grapt_provider::MAX_CODEX_TOOL_TEXT_BYTES);
                        overhead.bytes.images = overhead.bytes.images.saturating_add(declared);
                    }
                }
            }
            let unpreviewed =
                shell_preview::unpreviewed_builtin_tools(crate::tools::BUILTIN_TOOL_NAMES);
            structural::structural_admission_from_with_overhead(
                reader.inbox,
                &reader.continuation.artifacts,
                &reader.continuation.session,
                Some(from),
                Some(shell_preview::preview_budget(&unpreviewed)),
                overhead,
            )
            .map(|over| over.is_some())
        })
    }
}

/// Keep the measured body size paired with the attempt that consumes it.
pub(super) struct PlannedSummary {
    pub prepared: SummaryPreparation,
    pub planned: PlannedAttempt,
    pub plan: retained::SummaryPlan,
    pub sent_bytes: u64,
}

struct QuoteBounds {
    minimum: u64,
    maximum: u64,
    initial: Option<u64>,
}

impl QuoteBounds {
    fn new(history: u64, refused: Option<u64>) -> Self {
        Self {
            minimum: SUMMARY_INSTRUCTION.len() as u64 + 1,
            maximum: refused.map_or(history, |size| history.min(size.saturating_sub(1))),
            initial: Some(refused.map_or(history, |size| history.min(size / 2))),
        }
    }

    fn next(&mut self) -> Option<u64> {
        (self.minimum <= self.maximum).then(|| {
            self.initial
                .take()
                .unwrap_or_else(|| self.minimum + (self.maximum - self.minimum) / 2)
                .clamp(self.minimum, self.maximum)
        })
    }
}

/// Why no summary request fits and, after a refusal for size, how to go on.
fn unfitting_summary(size_refused: bool, why: &str) -> String {
    if size_refused {
        format!(
            "the provider refused a compaction request as too large and no smaller summary request fits ({why}). Shorten the prompt, start a new session, or switch to a model with a larger request limit"
        )
    } else {
        format!("summary request plus output reserve exceeds context budget ({why})")
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum SummaryPlanError {
    #[error("summary output token bound invalid")]
    InvalidOutputBound,
    #[error("{0}")]
    InvalidAuthority(#[source] grapt_config::policy::PolicyError),
    #[error("{:?}", .0.to_string())]
    InvalidToolVisibility(#[source] crate::target_authority::ToolVisibilityError),
    #[error("{0}")]
    TargetUnavailable(#[source] crate::target_authority::TargetError),
    #[error("{0}")]
    OutputBudgetUnavailable(#[source] crate::target_authority::OutputLimitError),
    #[error("{0}")]
    AnthropicBudgetUnavailable(#[source] crate::target_authority::OutputLimitError),
}

#[cfg(test)]
impl From<SummaryPlanError> for String {
    fn from(error: SummaryPlanError) -> Self {
        error.to_string()
    }
}
