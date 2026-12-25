//! What each route's events show of a provider still at work.
use super::coalesce_adapter::opened;
use super::*;
use crate::fragment::ProviderActivity::{self, Heartbeat, Working};
use crate::replay::ReplayBinding;
use crate::request::ProtocolFamily;
use crate::transport::fixtures::{responses_request, sse};

const ALIVE: Option<ProviderActivity> = Some(Heartbeat);
const WORK: Option<ProviderActivity> = Some(Working);

/// Feed one stream of `route` each payload, and require what it shows.
async fn hears(route: RouteDecoder, events: &[(&str, Option<ProviderActivity>)]) {
    let family = ProtocolFamily::OpenAiResponses;
    let (_fixture, _provider, mut stream) = opened(family, responses_request()).await;
    stream.route = route;
    for (payload, expected) in events {
        let heard = if matches!(stream.route, RouteDecoder::Bedrock(_)) {
            stream.decode(payload);
            stream.blocks.heard.take()
        } else {
            stream.feed_chunk(&sse(&[payload]))
        };
        assert_eq!(heard, *expected, "{payload}");
    }
}

/// An empty reasoning delta is a fragment, which speaks for itself. After a
/// finish, only a ping shows more to wait for.
#[tokio::test]
async fn hidden_thinking_is_work_and_a_status_or_ping_is_not() {
    let decoder = crate::routes::anthropic::AnthropicDecoder::new();
    hears(RouteDecoder::Anthropic(Box::new(decoder)), &[
        (r#"{"type":"message_start","message":{}}"#, ALIVE),
        (r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"d"}}"#, WORK),
        (r#"{"type":"content_block_stop","index":0}"#, ALIVE),
        (r#"{"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":""}}"#, ALIVE),
        (r#"{"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":""}}"#, ALIVE),
        (r#"{"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":"s"}}"#, WORK),
        (r#"{"type":"content_block_stop","index":1}"#, ALIVE),
        (r#"{"future":"shape"}"#, None),
        (r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#, ALIVE),
        (r#"{"type":"message_delta","delta":{}}"#, None),
        (r#"{"type":"ping"}"#, ALIVE),
        (r#"{"type":"message_stop"}"#, None),
        (r#"{"type":"ping"}"#, None),
    ]).await;
    hears(
        RouteDecoder::Responses(Box::default()),
        &[
            (r#"{"type":"response.in_progress"}"#, ALIVE),
            (
                r#"{"type":"response.output_item.added","item":{"type":"reasoning","id":"rs"}}"#,
                ALIVE,
            ),
            (
                r#"{"type":"response.reasoning_summary_part.added","item_id":"rs"}"#,
                WORK,
            ),
            (
                r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs"}}"#,
                WORK,
            ),
            (r#"{"type":"response.completed","response":{}}"#, None),
        ],
    )
    .await;
    hears(
        RouteDecoder::Compatible(Box::default()),
        &[
            (
                r#"{"choices":[{"delta":{"content":"","reasoning":null}}]}"#,
                ALIVE,
            ),
            (r#"{"choices":[{"delta":{"reasoning_content":""}}]}"#, WORK),
            (
                r#"{"choices":[{"delta":{"reasoning_details":[{"data":"opaque"}]}}]}"#,
                WORK,
            ),
            (r#"{}"#, None),
            (
                r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
                ALIVE,
            ),
            (r#"{"choices":[{"delta":{"reasoning":""}}]}"#, None),
        ],
    )
    .await;
    let decoder = crate::gemini::Decoder::new(ReplayBinding::fixture(), "attempt".into(), &[]);
    hears(
        RouteDecoder::Gemini(Box::new(decoder)),
        &[
            (r#"{"usageMetadata":{"thoughtsTokenCount":10}}"#, WORK),
            (r#"{"usageMetadata":{"thoughtsTokenCount":10}}"#, ALIVE),
            (r#"{"candidates":[{"finishReason":"STOP"}]}"#, ALIVE),
            (r#"{"usageMetadata":{"thoughtsTokenCount":20}}"#, None),
        ],
    )
    .await;
    let decoder = crate::routes::bedrock::BedrockDecoder::with_binding(ReplayBinding::fixture());
    hears(RouteDecoder::Bedrock(Box::new(decoder)), &[
        (r#"{"messageStart":{"role":"assistant"}}"#, ALIVE),
        (r#"{"contentBlockDelta":{"contentBlockIndex":0,"delta":{"reasoningContent":{"signature":"s"}}}}"#, WORK),
        (r#"{"contentBlockStop":{"contentBlockIndex":0}}"#, ALIVE),
        (r#"{"messageStop":{"stopReason":"end_turn"}}"#, ALIVE),
        (r#"{"futureEvent":{}}"#, None),
    ]).await;
    hears(RouteDecoder::Cohere(Box::new(crate::cohere::Decoder::new(&[], None))), &[
        (r#"{"type":"message-start"}"#, ALIVE),
        (r#"{"type":"content-start","index":0,"delta":{"message":{"content":{"type":"thinking","thinking":""}}}}"#, ALIVE),
    ]).await;
}
