//! Consumer-side model target authority and tool visibility contracts shared
//! between request planning and continuation compaction.

use std::sync::Arc;

use grapt_provider::{ProtocolFamily, ProviderRequest, ToolName, ToolVisibility};
use grapt_types::{
    CapabilityId, EffectClass, EgressAuthority, FilesystemAuthority, RealizedEnforcement,
    ResolvedCapability, ResolvedModelTarget,
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum TargetError {
    #[error("{0}")]
    Issue(#[from] grapt_platform::ConfigPublicationError),
    #[error("selected provider identity is invalid")]
    ProviderId,
    #[error("selected provider has no matching connection authority")]
    Connection,
    #[error("selected model identity is invalid")]
    ModelId,
    #[error("selected variant identity is invalid")]
    VariantId,
    /// A saved effort the model no longer offers would otherwise run at the
    /// provider's default without saying so.
    #[error("reasoning effort '{variant}' is no longer offered for {model}; {}", recover(.offered))]
    Variant {
        model: grapt_types::ModelId,
        variant: grapt_types::ModelVariantId,
        offered: Vec<grapt_types::ModelVariantId>,
    },
    #[error("{}", missing_context(.provider.as_str(), .model.as_str()))]
    Context {
        provider: grapt_types::ProviderId,
        model: grapt_types::ModelId,
    },
    #[cfg(test)]
    #[error("{0}")]
    Fixture(String),
}

fn recover(offered: &[grapt_types::ModelVariantId]) -> String {
    if offered.is_empty() {
        return "select the model again without a reasoning effort".to_owned();
    }
    let offered: Vec<&str> = offered.iter().map(|variant| variant.as_str()).collect();
    format!(
        "choose one of {} or select the model again without a reasoning effort",
        offered.join(", ")
    )
}

fn missing_context(provider: &str, model: &str) -> String {
    if provider == "custom" || grapt_connections::catalog::endpoint_provider(provider).is_some() {
        // An endpoint reports a model's window only while that model is
        // loaded; connecting it by name loads it and reads the window again.
        let base = if provider == "custom" {
            " --base-url <url>"
        } else {
            ""
        };
        return format!(
            "the server reported no context window for {provider}/{model} when it was connected; connect it by name with grapt login {provider}{base} --model {model}, adding --context-window <tokens> if the server still reports none"
        );
    }
    format!(
        "model inventory is missing a positive context limit for {provider}/{model}; provide model-catalog.json metadata or an account-models.json row with max_model_len before starting the provider"
    )
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum OutputLimitError {
    #[error("selected model catalog row is unavailable")]
    MissingModel,
    #[error("selected model output limit is unavailable")]
    MissingLimit,
    #[error("selected model output limit is invalid")]
    InvalidLimit,
    #[error("selected model output limit must be positive")]
    ZeroLimit,
    #[error("requested output budget must be positive")]
    ZeroBudget,
    #[error("selected model output limit cannot fit the minimum thinking budget")]
    ThinkingBudget,
}

/// The platform-owned issuer is adapted to this consumer port. It remains the
/// sole authority able to mint a fresh linear target for every attempt.
pub(crate) trait ProductTargetAuthority: Send + Sync + 'static {
    fn protocol_family(&self) -> ProtocolFamily;
    fn issue(&self) -> Result<ResolvedModelTarget, TargetError>;
    fn fallback_target(
        &self,
        _target: &grapt_provider::fallback::FallbackTarget,
    ) -> Result<Arc<dyn ProductTargetAuthority>, TargetError> {
        Err(TargetError::Connection)
    }
    fn context_tokens(&self) -> Option<u64> {
        None
    }
    fn effort_policy(&self) -> grapt_provider::EffortPolicy {
        Default::default()
    }
    /// The selected model's advertised total output ceiling, including
    /// thinking tokens, from the catalog's `/limit/output` row. Callers that
    /// copy this value into a provider request's output bound (capped at a
    /// quarter of the window outside the Anthropic protocol) have admission
    /// reserve that same bound via `admission::output_reserve`.
    fn model_output_limit(&self) -> Result<grapt_provider::MaxOutputTokens, OutputLimitError> {
        Err(OutputLimitError::MissingLimit)
    }
    /// The selected model's total output ceiling, including thinking tokens.
    fn anthropic_max_tokens(&self) -> Result<grapt_provider::MaxOutputTokens, OutputLimitError> {
        self.model_output_limit()
    }
    /// A requested output budget, capped by the selected model's reported ceiling.
    fn output_bound(
        &self,
        requested: u32,
    ) -> Result<grapt_provider::MaxOutputTokens, OutputLimitError> {
        grapt_provider::MaxOutputTokens::new(requested).ok_or(OutputLimitError::ZeroBudget)
    }
    fn anthropic_thinking(&self) -> Option<grapt_provider::ThinkingConfig> {
        None
    }
    fn request_encoding(&self) -> grapt_provider::RequestEncoding {
        Default::default()
    }
    fn image_input_supported(&self) -> bool {
        false
    }
    fn original_image_detail_supported(&self) -> bool {
        false
    }
    /// Required reasoning metadata declared by the compatible integration.
    fn compatible_reasoning_replay(&self) -> grapt_provider::CompatibleReasoningReplay {
        Default::default()
    }
    /// Whether a self-hosted compatible server bounds output itself, so the
    /// request carries no `max_tokens`.
    fn compatible_output_is_server_bounded(&self) -> bool {
        false
    }
    /// Whether the selected model's account catalog marks it Responses Lite.
    /// The reasoning the selected model's account catalog asks for.
    fn codex_reasoning(&self) -> grapt_provider::CodexReasoning {
        grapt_provider::CodexReasoning::default()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("product tool definition has an invalid name")]
pub(crate) struct ToolVisibilityError;

/// The visibility a coding attempt grants each tool it offers. A provider
/// compaction call offers the same tools, so it grants the same.
pub(crate) fn tool_visibilities(
    tools: &[grapt_provider::ToolDefinition],
) -> Result<Vec<ToolVisibility>, ToolVisibilityError> {
    tools
        .iter()
        .map(|definition| tool_visibility(&definition.name))
        .collect()
}

/// The visibility a coding attempt grants provider-hosted web search, when
/// its request offers it. A summary or provider compaction that extends that
/// request offers the same search, so it grants the same; `None` when the
/// request offers no hosted search.
pub(crate) fn hosted_visibility(
    request: &ProviderRequest,
) -> Option<Result<ToolVisibility, ToolVisibilityError>> {
    let offered = match request {
        ProviderRequest::OpenAiResponses(request) => request.web_search.is_some(),
        ProviderRequest::ChatGptCodex(request) => request.web_search.is_some(),
        ProviderRequest::OpenAiCompatible(_)
        | ProviderRequest::AnthropicMessages(_)
        | ProviderRequest::VertexAnthropic(_)
        | ProviderRequest::GoogleGemini(_)
        | ProviderRequest::VertexGemini(_)
        | ProviderRequest::BedrockConverse(_)
        | ProviderRequest::WatsonxChat(_)
        | ProviderRequest::CohereChat(_) => false,
    };
    offered.then(|| tool_visibility("web_search"))
}

pub(crate) fn tool_visibility(name: &str) -> Result<ToolVisibility, ToolVisibilityError> {
    let required = CapabilityId::derive(&ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::default(),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    ));
    Ok(ToolVisibility {
        tool: ToolName::new(name.to_owned()).ok_or(ToolVisibilityError)?,
        required,
        visible: true,
    })
}
