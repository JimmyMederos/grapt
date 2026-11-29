//! Replay bindings derived from typed route and credential coordinates.
use crate::authority::RouteBoundEndpoint;
use crate::protocol::ProtocolFamily;
use crate::route::ProviderEndpoint;
use grapt_types::{AccountId, CredentialVersion};
use sha2::Digest;

/// The request family and binding inputs of one provider attempt.
pub(crate) struct ReplayCoordinates<'a> {
    pub(crate) family: ProtocolFamily,
    pub(crate) endpoint: &'a ProviderEndpoint,
    pub(crate) account: &'a AccountId,
    pub(crate) credential: &'a CredentialVersion,
}

/// An extra replay restriction, never a capability or an authorization receipt.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ReplayBinding(pub(super) [u8; 32]);

impl std::fmt::Debug for ReplayBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReplayBinding([REDACTED])")
    }
}

impl ReplayBinding {
    pub(crate) fn for_bedrock(input: &ReplayCoordinates<'_>) -> Result<Self, &'static str> {
        let coordinates = Self::from_input(input)?;
        let mut hash = sha2::Sha256::new();
        hash.update(b"secode/bedrock-reasoning-binding/v1\0");
        hash.update(coordinates.0);
        Ok(Self(hash.finalize().into()))
    }

    pub(crate) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
    pub(crate) fn from_input(input: &ReplayCoordinates<'_>) -> Result<Self, &'static str> {
        if input.endpoint.base().len() > 16 * 1024 {
            return Err("replay endpoint exceeds its byte bound");
        }
        let url = input.endpoint.url();
        let parsed = reqwest::Url::parse(&url).map_err(|_| "replay endpoint is malformed")?;
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err("replay endpoint has unsupported credential-bearing components");
        }
        let coordinates = Self::from_fields([
            parsed.as_str(),
            input.endpoint.route().as_str(),
            input.account.as_str(),
            input.credential.as_str(),
        ])?;
        if input.family == ProtocolFamily::VertexAnthropic {
            let mut hash = sha2::Sha256::new();
            hash.update(b"secode/vertex-anthropic-replay-binding/v1\0");
            hash.update(coordinates.0);
            return Ok(Self(hash.finalize().into()));
        }
        Ok(coordinates)
    }

    /// The binding of a Responses reasoning replay: [`Self::from_input`]'s
    /// coordinates and the protocol family. The two Responses families share
    /// a wire shape, not their encrypted content.
    pub(crate) fn for_reasoning(input: &ReplayCoordinates<'_>) -> Option<Self> {
        let family: &[u8] = match input.family {
            ProtocolFamily::OpenAiResponses => b"openai-responses",
            ProtocolFamily::ChatGptCodex => b"chatgpt-codex",
            ProtocolFamily::AnthropicMessages
            | ProtocolFamily::VertexAnthropic
            | ProtocolFamily::OpenAiCompatible
            | ProtocolFamily::BedrockConverse
            | ProtocolFamily::GoogleGemini
            | ProtocolFamily::CohereChat
            | ProtocolFamily::WatsonxChat
            | ProtocolFamily::VertexGemini => return None,
        };
        let coordinates = Self::from_input(input).ok()?;
        let mut hash = sha2::Sha256::new();
        hash.update(b"secode/responses-reasoning-binding/v1\0");
        hash.update((family.len() as u64).to_be_bytes());
        hash.update(family);
        hash.update(coordinates.0);
        Some(Self(hash.finalize().into()))
    }

    /// The binding of a provider compaction item: the protocol family, route,
    /// account and credential version. Unlike [`Self::for_reasoning`] it
    /// leaves out the endpoint URL, so the product can check a stored item
    /// against its selected target BEFORE building a request and recover from
    /// durable history instead of sending an item the route cannot decrypt.
    pub(crate) fn for_compaction(input: &ReplayCoordinates<'_>) -> Option<Self> {
        Self::compaction_parts(
            input.family,
            input.endpoint.route(),
            input.account,
            input.credential,
        )
    }

    pub(crate) fn for_search(input: &ReplayCoordinates<'_>) -> Option<Self> {
        let coordinates = Self::for_reasoning(input)?;
        let mut hash = sha2::Sha256::new();
        hash.update(b"secode/responses-native-search-binding/v1\0");
        hash.update(coordinates.0);
        Some(Self(hash.finalize().into()))
    }

    pub(super) fn compaction_parts(
        family: ProtocolFamily,
        route: &grapt_types::ModelRouteId,
        account: &grapt_types::AccountId,
        credential: &grapt_types::CredentialVersion,
    ) -> Option<Self> {
        let family: &str = match family {
            ProtocolFamily::OpenAiResponses => "openai-responses",
            ProtocolFamily::ChatGptCodex => "chatgpt-codex",
            ProtocolFamily::AnthropicMessages
            | ProtocolFamily::VertexAnthropic
            | ProtocolFamily::OpenAiCompatible
            | ProtocolFamily::BedrockConverse
            | ProtocolFamily::GoogleGemini
            | ProtocolFamily::CohereChat
            | ProtocolFamily::WatsonxChat
            | ProtocolFamily::VertexGemini => return None,
        };
        let mut hash = sha2::Sha256::new();
        hash.update(b"secode/responses-compaction-binding/v1\0");
        for field in [
            family,
            route.as_str(),
            account.as_str(),
            credential.as_str(),
        ] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        Some(Self(hash.finalize().into()))
    }

    pub(super) fn from_fields(fields: [&str; 4]) -> Result<Self, &'static str> {
        let mut hash = sha2::Sha256::new();
        hash.update(b"secode/anthropic-replay-binding/v1\0");
        for field in fields {
            if field.len() > 16 * 1024 {
                return Err("replay binding field exceeds its byte bound");
            }
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        Ok(Self(hash.finalize().into()))
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self([0; 32])
    }
}
