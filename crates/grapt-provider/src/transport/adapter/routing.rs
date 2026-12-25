//! Protocol-family request URL, header assembly, scope verification, and
//! stream decoder selection for [`ProviderAdapter`].

use crate::codex::CodexError;
use crate::protocol::ProtocolFamily;
use crate::replay::ReplayBinding;
use crate::request::ProviderRequest;
use crate::transport::stream::RouteDecoder;

use super::{AttemptInput, ProviderAdapter, TURN_STATE_HEADER};

/// The Anthropic API version header value.
///
/// Required by the Messages API on every request; a request without it is
/// refused by the provider. Pinned as a constant rather than made configurable
/// because it selects the wire shape this crate's decoder was written against —
/// a caller who could change it could silently pair a new wire shape with an
/// old decoder.
///
/// Provenance: the oracle's `anthropic.ts` in the frozen
/// oracle at `42e4888cc0`.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// The `originator` header the oracle sends on the ChatGPT/Codex route
/// (`openai-codex.ts`). Held at its pre-rename value until the issuer and
/// backend are verified to accept a new originator.
const ORIGINATOR: &str = "secode"; // grapt-rename: keep

/// The beta a request declares when it changes effort among the conversation.
pub(super) const EFFORT_BETA: &str = "mid-conversation-output-config-2026-07-01";

impl ProviderAdapter {
    /// Assemble the family's headers.
    ///
    /// The credential places itself ([`CredentialLease::place`]); this function
    /// never sees the material. The placement is the capability's, so an
    /// Anthropic key cannot arrive as a bearer token because a caller picked
    /// the wrong adapter.
    pub(super) fn headers(
        &self,
        client: &reqwest::Client,
        input: &AttemptInput,
        family: ProtocolFamily,
        turn_state: Option<&str>,
    ) -> Result<reqwest::RequestBuilder, CodexError> {
        let request = input
            .lease
            .place(client.post(
                request_url(input).map_err(|reason| CodexError::RequestBuild {
                    reason: reason.into(),
                })?,
            ))
            .map_err(|error| CodexError::RequestBuild {
                reason: error.to_string(),
            })?;
        let request = request
            .header("user-agent", input.user_agent.as_str())
            .header(
                "accept",
                if family == ProtocolFamily::BedrockConverse {
                    "application/vnd.amazon.eventstream"
                } else {
                    "text/event-stream"
                },
            )
            .header("content-type", "application/json");

        let request = match input.endpoint.cloudflare() {
            Some(scope) if scope.wire() == grapt_types::cloudflare::CloudflareWire::Chat => {
                request.header("cf-aig-gateway-id", scope.gateway().as_str())
            }
            _ => request,
        };
        Ok(match family {
            ProtocolFamily::ChatGptCodex => {
                let request = match turn_state {
                    Some(token) => request.header(TURN_STATE_HEADER, token),
                    None => request,
                };
                let request = request
                    .header("originator", ORIGINATOR)
                    .header("version", grapt_types::CODEX_COMPATIBILITY_VERSION)
                    .header("chatgpt-account-id", input.lease.account().as_str());
                // Copyright 2025 OpenAI, Apache-2.0. Modified by Grapt:
                // keep our own originator and typed Session identity. Cache
                // affinity may share a bucket; thread identity never does.
                let request = match &input.request {
                    ProviderRequest::ChatGptCodex(codex) => {
                        let request = match &codex.prompt_cache_key {
                            Some(key) => request.header("session-id", key.session_header()),
                            None => request,
                        };
                        match codex.turn.thread_id() {
                            Some(thread) => request
                                .header("thread-id", thread)
                                .header("x-client-request-id", thread),
                            None => request,
                        }
                    }
                    _ => request,
                };
                request
            }
            ProtocolFamily::AnthropicMessages | ProtocolFamily::VertexAnthropic => {
                let request = request.header("anthropic-version", ANTHROPIC_VERSION);
                if matches!(&input.request, ProviderRequest::AnthropicMessages(native) | ProviderRequest::VertexAnthropic(native) if native.effort.updates())
                {
                    request.header("anthropic-beta", EFFORT_BETA)
                } else {
                    request
                }
            }
            ProtocolFamily::OpenAiCompatible => crate::transport::gateway_headers::compatible(
                request,
                &input.request,
                input.endpoint.base(),
            ),
            // The public Responses route and these families send no
            // vendor-specific extra header. Named rather than caught by a
            // wildcard so that adding a family is a compile error here.
            ProtocolFamily::OpenAiResponses
            | ProtocolFamily::BedrockConverse
            | ProtocolFamily::GoogleGemini
            | ProtocolFamily::CohereChat
            | ProtocolFamily::WatsonxChat
            | ProtocolFamily::VertexGemini => request,
        })
    }
}

/// Whether the request asks for a provider compaction.
fn triggers_compaction(request: &ProviderRequest) -> bool {
    let input = match request {
        ProviderRequest::OpenAiResponses(request) => &request.input,
        ProviderRequest::ChatGptCodex(request) => &request.input,
        ProviderRequest::AnthropicMessages(_)
        | ProviderRequest::VertexAnthropic(_)
        | ProviderRequest::OpenAiCompatible(_)
        | ProviderRequest::BedrockConverse(_)
        | ProviderRequest::GoogleGemini(_)
        | ProviderRequest::CohereChat(_)
        | ProviderRequest::WatsonxChat(_)
        | ProviderRequest::VertexGemini(_) => return false,
    };
    input
        .iter()
        .any(|item| matches!(item, crate::CodexInputItem::CompactionTrigger))
}

pub(super) fn verify_scope(input: &AttemptInput, family: ProtocolFamily) -> Result<(), CodexError> {
    // The endpoint's family and the request's family must agree. They are
    // set independently — the endpoint by configuration, the request by the
    // runtime — so a disagreement means an Anthropic body is about to be
    // posted to an OpenAI path, and it is refused before a socket exists
    // rather than diagnosed later from a 404.
    if input.lease.cloudflare() != input.endpoint.cloudflare() {
        return Err(CodexError::RequestBuild {
            reason: "credential gateway scope differs from the endpoint; reconnect Cloudflare and pick its model".to_owned(),
        });
    }
    if input.endpoint.family() != family {
        return Err(CodexError::RequestBuild {
            reason: "the endpoint's protocol family does not match the request's".to_owned(),
        });
    }

    if input.lease.messages_auth() != input.endpoint.messages_auth()
        || !crate::credential_can_authenticate(
            family,
            input.endpoint.cloudflare(),
            input.endpoint.messages_auth(),
            input.lease.placement(),
        )
    {
        return Err(CodexError::RequestBuild {
            reason: "Messages authentication differs from its captured credential; reconnect and pick its model".into(),
        });
    }
    Ok(())
}

fn verify_replay_bindings(
    items: &[crate::CodexInputItem],
    binding: &ReplayBinding,
    reason: &'static str,
) -> Result<(), CodexError> {
    for item in items {
        if let crate::CodexInputItem::ProviderReplay(replay) = item {
            if !replay.bound_to(binding) {
                return Err(CodexError::RequestBuild {
                    reason: reason.into(),
                });
            }
        }
    }
    Ok(())
}

pub(super) fn decoder_for(
    input: &AttemptInput,
    usage_only: bool,
) -> Result<RouteDecoder, CodexError> {
    let coordinates = input.replay_coordinates();
    Ok(match coordinates.family {
        ProtocolFamily::BedrockConverse => {
            let binding = ReplayBinding::for_bedrock(&coordinates).map_err(|reason| {
                CodexError::RequestBuild {
                    reason: reason.into(),
                }
            })?;
            let ProviderRequest::BedrockConverse(request) = &input.request else {
                return Err(CodexError::RequestBuild {
                    reason: "replay protocol mismatch".into(),
                });
            };
            verify_replay_bindings(
                &request.messages,
                &binding,
                "Bedrock replay routing or credential binding changed",
            )?;
            RouteDecoder::Bedrock(Box::new(
                crate::routes::bedrock::BedrockDecoder::with_binding(binding),
            ))
        }
        ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex => {
            let route = if coordinates.family == ProtocolFamily::OpenAiResponses {
                crate::usage::UsageRoute::OpenAiResponses
            } else {
                crate::usage::UsageRoute::ChatGptCodex
            };
            let search = input
                .request
                .web_search()
                .and_then(|_| ReplayBinding::for_search(&coordinates));
            RouteDecoder::Responses(Box::new(
                crate::routes::responses::ResponsesDecoder::for_route(route)
                    .replaying(ReplayBinding::for_reasoning(&coordinates))
                    .compacting(ReplayBinding::for_compaction(&coordinates))
                    .triggered(triggers_compaction(&input.request))
                    .searching(search),
            ))
        }
        ProtocolFamily::AnthropicMessages | ProtocolFamily::VertexAnthropic => {
            let binding = ReplayBinding::from_input(&coordinates).map_err(|reason| {
                CodexError::RequestBuild {
                    reason: reason.into(),
                }
            })?;
            let (ProviderRequest::AnthropicMessages(request)
            | ProviderRequest::VertexAnthropic(request)) = &input.request
            else {
                return Err(CodexError::RequestBuild {
                    reason: "replay protocol mismatch".into(),
                });
            };
            verify_replay_bindings(
                &request.messages,
                &binding,
                "provider replay routing or credential binding changed",
            )?;
            RouteDecoder::Anthropic(Box::new(
                crate::routes::anthropic::AnthropicDecoder::with_binding(binding)
                    .searching(request.web_search.as_ref().map(|search| search.max_uses()))
                    .instruction_mode(request.instruction_mode)
                    .usage_only(usage_only),
            ))
        }
        ProtocolFamily::GoogleGemini | ProtocolFamily::VertexGemini => {
            let binding = ReplayBinding::from_input(&coordinates).map_err(|reason| {
                CodexError::RequestBuild {
                    reason: reason.into(),
                }
            })?;
            let (ProviderRequest::GoogleGemini(request) | ProviderRequest::VertexGemini(request)) =
                &input.request
            else {
                return Err(CodexError::RequestBuild {
                    reason: "Gemini protocol mismatch".into(),
                });
            };
            verify_replay_bindings(
                &request.messages,
                &binding,
                "Gemini replay routing or credential binding changed",
            )?;
            RouteDecoder::Gemini(Box::new(crate::gemini::Decoder::new(
                binding,
                input.attempt.as_str().into(),
                &request.tools,
            )))
        }
        ProtocolFamily::CohereChat => RouteDecoder::Cohere(Box::new(crate::cohere::Decoder::new(
            input.request.tools(),
            input.request.tool_choice(),
        ))),
        ProtocolFamily::WatsonxChat => RouteDecoder::Compatible(Box::new(
            crate::routes::compat::CompatibleDecoder::watsonx(&input.attempt),
        )),
        ProtocolFamily::OpenAiCompatible => {
            RouteDecoder::Compatible(Box::new(crate::routes::compat::CompatibleDecoder::new()))
        }
    })
}

pub(super) fn request_url(input: &AttemptInput) -> Result<String, &'static str> {
    match input.request.family() {
        ProtocolFamily::GoogleGemini | ProtocolFamily::VertexGemini => {
            crate::route::gemini_stream_url(
                input.endpoint.base(),
                input.request.model().model().as_str(),
            )
        }
        ProtocolFamily::VertexAnthropic => crate::vertex_anthropic::url(
            input.endpoint.base(),
            input.request.model().model().as_str(),
        ),
        ProtocolFamily::WatsonxChat => Ok(crate::watsonx::stream_url(input.endpoint.base())),
        _ => input.endpoint.url_for(input.request.model()),
    }
}
