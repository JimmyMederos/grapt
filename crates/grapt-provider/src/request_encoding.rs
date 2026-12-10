//! The same request projection for transport and conservative local sizing.
use crate::routes::body::{anthropic_body, codex_body, compatible_body, openai_responses_body};
use crate::{CompatibleProtocol, ProviderRequest};
use grapt_types::{cloudflare::CloudflareGatewayScope, WatsonxProjectId};
use std::io::{self, Write};

/// Why a request could not be sized for send.
///
/// - [`RequestEncodingError::Refused`] — the request was refused while its
///   body was built for this encoding, or its image estimate overflowed:
///   validation, not I/O.
/// - [`RequestEncodingError::Io`] — the sizing writer failed: the encoded
///   request exceeded its byte bound, or serialization failed against the
///   writer. The serde failure is kept as the cause.
#[derive(Debug, thiserror::Error)]
pub enum RequestEncodingError {
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    Body(&'static str),
    #[error("Cloudflare scope does not match the request protocol")]
    CloudflareScopeMismatch,
    #[error("Cloudflare does not support this protocol")]
    CloudflareUnsupportedProtocol,
    #[error("the model does not belong to the selected Cloudflare provider")]
    CloudflareModel(#[source] grapt_types::cloudflare::CloudflareModelError),
    #[error("{0}")]
    Io(#[source] serde_json::Error),
}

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

    /// Encoded bytes plus the existing image allowance, never reported usage.
    /// It sizes what send carries: replays this request's protocol can never
    /// send, such as a switched target's, are dropped before sending, so
    /// here too; encoding them would refuse a request send accepts.
    pub fn estimate(&self, request: &ProviderRequest) -> Result<u64, RequestEncodingError> {
        let mut request = request.clone();
        crate::replay_filter::drop_foreign_replays(&mut request);
        let body = self.body(&request)?;
        let mut count = Counter(0);
        serde_json::to_writer(&mut count, &body).map_err(RequestEncodingError::Io)?;
        let items = match &request {
            ProviderRequest::OpenAiResponses(r) => &r.input,
            ProviderRequest::ChatGptCodex(r) => &r.input,
            ProviderRequest::AnthropicMessages(r) | ProviderRequest::VertexAnthropic(r) => {
                &r.messages
            }
            ProviderRequest::OpenAiCompatible(r) | ProviderRequest::WatsonxChat(r) => &r.messages,
            ProviderRequest::BedrockConverse(r) => &r.messages,
            ProviderRequest::GoogleGemini(r) | ProviderRequest::VertexGemini(r) => &r.messages,
            ProviderRequest::CohereChat(r) => &r.messages,
        };
        items.iter().try_fold(count.0, |count, item| {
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
            return crate::transport::cloudflare::body(request, scope);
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
