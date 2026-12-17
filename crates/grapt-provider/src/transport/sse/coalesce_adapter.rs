//! Exact read boundaries through the production adapter's framing/route path.
//! HTTP writes cannot promise reqwest read boundaries, so a real adapter open
//! supplies the stream and this module drives its shared socket-chunk handler.
use super::*;
use crate::fragment::{AdapterState, FinishReason};
use crate::request::ProtocolFamily;
use crate::transport::adapter::ProviderOpen;
use crate::transport::fixtures::{
    adapter, compat_request, drain, input, responses_request, serve, sse,
};

async fn fragments(bytes: &[u8], chunk_size: usize) -> Vec<AttemptFragment> {
    let fixture = serve(200, &[], Vec::new()).await;
    let provider = adapter(1);
    let open = provider
        .open(input(
            "sse-coalesce",
            &fixture.base,
            ProtocolFamily::OpenAiResponses,
            responses_request(),
        ))
        .await
        .unwrap_or_else(|error| panic!("adapter open: {error}"));
    let ProviderOpen::Streaming(mut stream) = open else {
        panic!("adapter did not open a stream")
    };
    for chunk in bytes.chunks(chunk_size) {
        stream.feed_chunk(chunk);
        if stream.finished {
            break;
        }
    }
    assert!(
        stream.finished,
        "test response must contain a terminal or a framing refusal"
    );
    assert_eq!(
        provider.active_len(),
        0,
        "terminal must release capacity before drop"
    );
    drain(ProviderOpen::Streaming(stream)).await
}

fn padded_compaction() -> Vec<u8> {
    // Same four ignored padding fields as product's sc-oversize-envelope.
    let mut bytes = String::new();
    for index in 0..4 {
        bytes.push_str(&format!("data: {{\"type\":\"response.output_item.done\",\"item\":{{\"type\":\"compaction\",\"id\":\"cmp_sc_{index}\",\"encrypted_content\":\"SC_PROVIDER_COMPACTED\",\"padding\":\"{}\"}}}}\n\n", "p".repeat(100_000)));
    }
    bytes.push_str("data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":19000,\"output_tokens\":300,\"total_tokens\":19300}}}\n\n");
    bytes.into_bytes()
}

#[tokio::test]
async fn sc_oversize_envelope_reaches_product_with_identical_adapter_states() {
    let bytes = padded_compaction();
    let coalesced = fragments(&bytes, bytes.len()).await;
    assert!(
        coalesced.iter().any(|fragment| matches!(
            fragment,
            AttemptFragment::ProviderTerminal {
                finish: FinishReason::Stop,
                ..
            }
        )),
        "COALESCED_COMPACTION_MALFORMED: {coalesced:?}"
    );
    let states: Vec<&[u8]> = coalesced
        .iter()
        .filter_map(|fragment| match fragment {
            AttemptFragment::ReasoningClosed { state, .. } => state.capture_bytes(),
            _ => None,
        })
        .collect();
    assert_eq!(states.len(), 4);
    assert!(states
        .iter()
        .all(|state| state.len() <= AdapterState::MAX_BYTES));
    assert!(states.iter().map(|state| state.len()).sum::<usize>() > 320 * 1024);
    for chunk_size in [64 * 1024, 100_000] {
        assert_eq!(fragments(&bytes, chunk_size).await, coalesced);
    }
}

#[tokio::test]
async fn an_oversized_frame_has_identical_adapter_failure_across_reads() {
    let bytes = format!(
        "data: {}\n\n",
        "x".repeat(crate::transport::sse::MAX_FRAME_BYTES + 1)
    )
    .into_bytes();
    let coalesced = fragments(&bytes, bytes.len()).await;
    assert!(coalesced.iter().any(|fragment| matches!(fragment,
        AttemptFragment::ProviderFailure { class: ProviderFailureClass::InvalidProviderOutput, message, .. }
        if message == "the provider stream exceeded the adapter capture bound")));
    for chunk_size in [64 * 1024, AdapterState::MAX_BYTES] {
        assert_eq!(fragments(&bytes, chunk_size).await, coalesced);
    }
}

/// `[DONE]` settles a finish the route holds, with its trailing usage, before
/// HTTP EOF; after an unfinished response it settles nothing.
#[tokio::test]
async fn done_settles_only_a_held_finish_and_keeps_its_usage() {
    let finish = r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#;
    let partial = r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":null}]}"#;
    let usage = r#"{"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":2}}"#;
    for (events, settles) in [
        ([finish, usage, "[DONE]"], true),
        ([partial, usage, "[DONE]"], false),
        ([partial, "[DONE]", finish], false),
    ] {
        for split in [true, false] {
            let fixture = serve(200, &[], Vec::new()).await;
            let provider = adapter(1);
            let family = ProtocolFamily::OpenAiCompatible;
            let open = provider
                .open(input("sse-done", &fixture.base, family, compat_request()))
                .await
                .unwrap_or_else(|error| panic!("adapter open: {error}"));
            let ProviderOpen::Streaming(mut stream) = open else {
                panic!("adapter did not open a stream")
            };
            let mut bytes = sse(&events);
            if settles {
                bytes.extend(sse(&[r#"{"error":{"message":"late"}}"#, "garbage"]));
                bytes.push(0xff);
            }
            for chunk in bytes.chunks(if split { 1 } else { bytes.len() }) {
                stream.feed_chunk(chunk);
            }
            assert_eq!(stream.finished, settles);
            assert_eq!(provider.active_len(), usize::from(!settles));
            let terminal = stream.pending.iter().any(|fragment| {
                matches!(
                    fragment,
                    AttemptFragment::ProviderTerminal {
                        finish: FinishReason::Stop,
                        usage: Some(_),
                        ..
                    }
                )
            });
            assert_eq!(terminal, settles, "{:?}", stream.pending);
        }
    }
}

#[tokio::test]
async fn gemini_keeps_usage_after_done_until_eof() -> Result<(), Box<dyn std::error::Error>> {
    use crate::transport::fixtures::{model, user};
    let fixture = serve(200, &[], Vec::new()).await;
    let request = crate::request::ProviderRequest::GoogleGemini(crate::GoogleGeminiRequest {
        model: model("google", "gemini-fixture"),
        messages: vec![user("hello").into()],
        max_tokens: None,
        tools: Vec::new(),
        tool_choice: None,
    });
    let provider = adapter(1);
    let ProviderOpen::Streaming(mut stream) = provider
        .open(input(
            "gemini-done",
            &fixture.base,
            ProtocolFamily::GoogleGemini,
            request,
        ))
        .await?
    else {
        panic!("expected Gemini stream");
    };
    stream.feed_chunk(&sse(&[
        r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}"#,
        "[DONE]",
        r#"{"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":4,"totalTokenCount":15}}"#,
    ]));
    assert!(!stream.finished);
    let fragments = drain(ProviderOpen::Streaming(stream)).await;
    assert!(
        fragments.iter().any(|f| matches!(
            f,
            AttemptFragment::ProviderTerminal {
                usage: Some(_),
                finish: FinishReason::Stop,
                ..
            }
        )),
        "{fragments:?}"
    );
    Ok(())
}
