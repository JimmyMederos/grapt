//! Product-authored compaction recovery copy, never provider diagnostic text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionRecovery {
    Context,
    Authentication,
    Quota,
    UsageLimit {
        reset: Option<grapt_types::provider_limit::ProviderLimitReset>,
    },
    Transient,
    Other,
    NoProgress,
    DidNotFit,
    PayloadDidNotFit,
    Unfittable,
}

impl CompactionRecovery {
    pub fn message(self) -> String {
        match self {
            Self::Context => "Automatic compaction failed after a context overflow. Change the model or context budget, rewind, or request /compact to retry.",
            Self::Authentication => "Automatic compaction failed after an authentication failure. Sign in again, then send another prompt.",
            Self::Quota => "Automatic compaction failed after a credit or quota failure. Restore credit, then send another prompt.",
            Self::Transient => "Automatic compaction failed after a transient failure. Send another prompt or request /compact to retry.",
            Self::NoProgress => "Automatic compaction made no progress. Your history is intact; the next prompt retries with less history. If that still does not fit, shorten the prompt or choose a model with a larger context window.",
            Self::DidNotFit => "The compacted context still did not fit the model's context window. Your history is intact; the next prompt retries with less history. If that still does not fit, shorten the prompt or choose a model with a larger context window.",
            Self::PayloadDidNotFit => "The compacted context still exceeded the request structural limit (payload size for text or images, or item/image count). Your history is intact; the next prompt retries with less history. If that still does not fit, reduce large tool outputs, tool calls, or images in the active turn.",
            Self::Unfittable => "The protected minimum context (governing objective, current input, instructions, and live tool exchange) exceeds this model's context window and output headroom. Your prior session state is intact. Switch to a model with a larger context window, shorten the current input or instructions, or start a fresh session.",
            Self::Other => "Automatic compaction failed. Change the model or context budget, rewind, or request /compact to retry.",
            Self::UsageLimit { reset } => return format!(
                "Automatic compaction failed. {} Switch accounts, then send another prompt.",
                super::provider_limit_message(reset)
            ),
        }.to_owned()
    }
}
