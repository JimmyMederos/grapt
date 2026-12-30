//! The same request projection for transport and conservative local sizing.
use crate::routes::body::{
    anthropic_body, anthropic_body_with_model, codex_body, compatible_body, openai_responses_body,
    openai_responses_body_with_model,
};
use crate::{CompatibleProtocol, ProviderRequest, RequestEncodingError};
use grapt_types::{cloudflare::CloudflareGatewayScope, WatsonxProjectId};
use std::io::{self, Write};

#[derive(Debug, Clone)]
pub struct RequestEncoding {
    compatible: CompatibleProtocol,
    cloudflare: Option<CloudflareGatewayScope>,
    watsonx_project: Option<WatsonxProjectId>,
    service_tier: Option<crate::ServiceTier>,
}
impl Default for RequestEncoding {
    fn default() -> Self {
        Self::new(CompatibleProtocol::OpenAi, None, None)
    }
}
impl RequestEncoding {
    pub fn new(
        compatible: CompatibleProtocol,
        cloudflare: Option<CloudflareGatewayScope>,
        watsonx_project: Option<WatsonxProjectId>,
    ) -> Self {
        Self {
            compatible,
            cloudflare,
            watsonx_project,
            service_tier: None,
        }
    }
    pub fn with_service_tier(mut self, tier: Option<crate::ServiceTier>) -> Self {
        self.service_tier = tier;
        self
    }

    /// Serialized JSON body bytes, excluding any token or geometry reserves.
    pub fn wire_bytes(&self, request: &ProviderRequest) -> Result<u64, RequestEncodingError> {
        // Only a replay can be dropped, so only then is a copy needed.
        let replays = |item| matches!(item, &crate::CodexInputItem::ProviderReplay(_));
        let body = if request.items().iter().any(replays) {
            let mut request = request.clone();
            crate::replay_filter::drop_foreign_replays(&mut request);
            self.body(&request)?
        } else {
            self.body(request)?
        };
        let mut count = Counter(0);
        serde_json::to_writer(&mut count, &body).map_err(RequestEncodingError::Io)?;
        Ok(count.0)
    }

    /// Encoded bytes plus the existing image allowance, never reported usage.
    /// It sizes what send carries: replays this request's protocol can never
    /// send, such as a switched target's, are dropped before sending, so
    /// here too; encoding them would refuse a request send accepts.
    pub fn estimate(&self, request: &ProviderRequest) -> Result<u64, RequestEncodingError> {
        let count = self.wire_bytes(request)?;
        request.items().iter().try_fold(count, |count, item| {
            let images = match item {
                crate::CodexInputItem::ImageUser { images, .. }
                | crate::CodexInputItem::ImageToolOutput { images, .. } => {
                    images.estimated_tokens()
                }
                _ => 0,
            };
            count.checked_add(images).ok_or_else(|| {
                RequestEncodingError::Refused("request image estimate overflowed".to_owned())
            })
        })
    }

    /// [`Self::estimate`] with the opaque replays send carries charged as
    /// [`crate::opaque_tokens`] rather than a token per byte.
    pub fn estimate_tokens(&self, request: &ProviderRequest) -> Result<u64, RequestEncodingError> {
        let encoded = self.estimate(request)?;
        let opaque = |request: &ProviderRequest| {
            let replays = request.items().iter().filter_map(|item| match item {
                crate::CodexInputItem::ProviderReplay(replay) if replay.is_opaque() => {
                    Some(replay.byte_len() as u64)
                }
                _ => None,
            });
            replays.fold(0u64, u64::saturating_add)
        };
        if opaque(request) == 0 {
            return Ok(encoded);
        }
        let mut sent = request.clone();
        crate::replay_filter::drop_foreign_replays(&mut sent);
        let bytes = opaque(&sent);
        Ok(encoded
            .saturating_sub(bytes)
            .saturating_add(crate::opaque_tokens(bytes)))
    }

    pub(crate) fn body(
        &self,
        request: &ProviderRequest,
    ) -> Result<serde_json::Value, RequestEncodingError> {
        let mut body = self.project(request)?;
        if let Some(tier) = self.service_tier.filter(|_| self.cloudflare.is_none()) {
            match request {
                ProviderRequest::OpenAiResponses(_) | ProviderRequest::OpenAiCompatible(_) => {
                    body.as_object_mut()
                        .ok_or(RequestEncodingError::Body(
                            "OpenAI request body must be an object",
                        ))?
                        .insert("service_tier".to_owned(), tier.as_str().into());
                }
                ProviderRequest::ChatGptCodex(_)
                | ProviderRequest::AnthropicMessages(_)
                | ProviderRequest::VertexAnthropic(_)
                | ProviderRequest::BedrockConverse(_)
                | ProviderRequest::GoogleGemini(_)
                | ProviderRequest::VertexGemini(_)
                | ProviderRequest::CohereChat(_)
                | ProviderRequest::WatsonxChat(_) => {}
            }
        }
        Ok(body)
    }

    fn project(
        &self,
        request: &ProviderRequest,
    ) -> Result<serde_json::Value, RequestEncodingError> {
        if let Some(scope) = self.cloudflare.as_ref() {
            return cloudflare_body(request, scope);
        }
        match request {
            ProviderRequest::OpenAiResponses(request) => openai_responses_body(request),
            ProviderRequest::ChatGptCodex(request) => codex_body(request),
            ProviderRequest::AnthropicMessages(request) => anthropic_body(request),
            ProviderRequest::VertexAnthropic(request) => crate::vertex_anthropic::body(request),
            ProviderRequest::OpenAiCompatible(request) => compatible_body(request, self.compatible),
            ProviderRequest::BedrockConverse(request) => crate::routes::bedrock::body(request),
            ProviderRequest::GoogleGemini(request) | ProviderRequest::VertexGemini(request) => {
                crate::gemini::body(request)
            }
            ProviderRequest::CohereChat(request) => crate::cohere::body(request),
            ProviderRequest::WatsonxChat(request) => crate::watsonx::body(
                request,
                self.watsonx_project
                    .as_ref()
                    .ok_or(RequestEncodingError::Body(
                        "Connect watsonx with an IBM project before starting a request",
                    ))?,
            ),
        }
        .map_err(RequestEncodingError::Body)
    }
}
/// Project a scoped gateway model without changing its issued identity.
fn cloudflare_body(
    request: &ProviderRequest,
    scope: &CloudflareGatewayScope,
) -> Result<serde_json::Value, RequestEncodingError> {
    if crate::credential_placement(
        request.family(),
        Some(scope),
        crate::MessagesAuthMode::ApiKey,
    )
    .is_none()
    {
        return Err(RequestEncodingError::CloudflareScopeMismatch);
    }
    let wire_model = scope
        .wire_model(request.model().model())
        .map_err(RequestEncodingError::CloudflareModel)?;
    match request {
        ProviderRequest::OpenAiResponses(request) => {
            openai_responses_body_with_model(request, &wire_model)
        }
        ProviderRequest::AnthropicMessages(request) => {
            anthropic_body_with_model(request, &wire_model)
        }
        ProviderRequest::OpenAiCompatible(request) => {
            compatible_body(request, crate::CompatibleProtocol::OpenAi)
        }
        ProviderRequest::ChatGptCodex(_)
        | ProviderRequest::BedrockConverse(_)
        | ProviderRequest::GoogleGemini(_)
        | ProviderRequest::CohereChat(_)
        | ProviderRequest::VertexGemini(_)
        | ProviderRequest::VertexAnthropic(_)
        | ProviderRequest::WatsonxChat(_) => {
            return Err(RequestEncodingError::CloudflareUnsupportedProtocol)
        }
    }
    .map_err(RequestEncodingError::Body)
}

struct Counter(u64);
impl Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len() as u64)
            .filter(|count| *count <= 64 * 1024 * 1024)
            .ok_or_else(|| io::Error::other("encoded request exceeds its byte bound"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::RequestEncodingError;

    #[test]
    fn wire_bytes_include_json_escapes_but_exclude_image_reserves(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut request = crate::transport::fixtures::responses_request();
        let image = crate::InputImage::try_new(
            crate::ImageMedia::Png,
            "AAAA".into(),
            crate::ImageDetail::High,
            1024,
            1024,
        )?;
        let reserve = image.estimated_tokens();
        let crate::ProviderRequest::OpenAiResponses(body) = &mut request else {
            return Err("responses fixture".into());
        };
        body.input.push(crate::CodexInputItem::ImageUser {
            text: crate::CodexToolText::try_new("a\n\"b\"".into())?,
            images: crate::InputImages::try_new(vec![image])?,
        });
        body.input.push(crate::CodexInputItem::CompactionTrigger);
        let encoding = super::RequestEncoding::default();
        let bytes = serde_json::to_vec(&encoding.body(&request)?)?.len() as u64;
        assert_eq!(encoding.wire_bytes(&request)?, bytes);
        assert_eq!(encoding.estimate(&request)?, bytes + reserve);
        Ok(())
    }

    #[test]
    fn a_sizing_failure_keeps_its_cause_and_message() {
        let cause = match serde_json::from_slice::<serde_json::Value>(b"not json") {
            Ok(_) => panic!("non-JSON must not parse"),
            Err(error) => error,
        };
        let message = cause.to_string();
        let error = RequestEncodingError::Io(cause);
        assert_eq!(error.to_string(), message);
        assert!(std::error::Error::source(&error).is_some());
    }
}
