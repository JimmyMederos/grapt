//! Protocol identity and provider wire modes shared by routing and requests.

/// Which protocol family a request belongs to, for diagnostics and routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtocolFamily {
    GoogleGemini,
    CohereChat,
    VertexGemini,
    OpenAiResponses,
    ChatGptCodex,
    AnthropicMessages,
    VertexAnthropic,
    OpenAiCompatible,
    BedrockConverse,
    WatsonxChat,
}

impl ProtocolFamily {
    pub fn is_vertex(self) -> bool {
        matches!(self, Self::VertexGemini | Self::VertexAnthropic)
    }

    pub fn is_anthropic(self) -> bool {
        matches!(self, Self::AnthropicMessages | Self::VertexAnthropic)
    }
}

/// A compatible API's fixed request format, selected from its catalogue identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatibleProtocol {
    OpenAi,
    Groq,
    CompletionTokens,
}

/// Provenance for opaque native thinking state; this is not a vendor parameter.
/// Existing signed history keeps its original instruction representation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AnthropicInstructionMode {
    #[default]
    CurrentPrefix,
    Epochs,
    /// Every System message joins the leading `system` field, for a model that
    /// refuses them among the conversation.
    SystemPrefix,
}
