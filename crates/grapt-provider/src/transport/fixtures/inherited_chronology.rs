//! Which refusals of a conversation-level System message are worth one resend.
use super::turn_tests::serve_steps;
use super::*;

const REFUSED: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages: role system is not accepted"}}"#;
const OVERFLOW: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 250000 tokens > 200000 maximum"}}"#;

fn updated(model_name: &str) -> crate::ProviderRequest {
    let crate::ProviderRequest::AnthropicMessages(mut request) = anthropic_request() else {
        panic!("native Anthropic fixture");
    };
    request.model = model("anthropic", model_name);
    request.messages.push(
        crate::request::InputMessage {
            role: crate::request::MessageRole::System,
            content: "New instructions".to_owned(),
        }
        .into(),
    );
    crate::ProviderRequest::AnthropicMessages(request)
}

/// A first turn: its body is the same in both forms, so only the beta header
/// can be refused.
fn first_turn(model_name: &str) -> crate::ProviderRequest {
    let mut request = updated(model_name);
    if let crate::ProviderRequest::AnthropicMessages(native) = &mut request {
        native.messages.pop();
        native.effort.mode = crate::EffortMode::Chronological;
    }
    request
}

fn attempt(base: &str, request: crate::ProviderRequest) -> AttemptInput {
    input(
        "att_inherited",
        base,
        ProtocolFamily::AnthropicMessages,
        request,
    )
}

#[tokio::test]
async fn a_refused_update_or_beta_header_is_resent_and_then_remembered(
) -> Result<(), Box<dyn std::error::Error>> {
    let answer = sse(&[
        r#"{"type":"message_start","message":{"usage":{"input_tokens":5}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text"}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
        r#"{"type":"message_stop"}"#,
    ]);
    for (form, betas) in [
        (updated as fn(&str) -> _, [false; 3]),
        (first_turn, [true, false, false]),
    ] {
        let (base, heads) = serve_steps(vec![
            (
                400,
                "content-type: application/json\r\n",
                REFUSED.as_bytes().to_vec(),
            ),
            (200, "content-type: text/event-stream\r\n", answer.clone()),
        ])
        .await;
        let adapter = adapter(2);
        for _ in 0..2 {
            let request = form("claude-opus-6");
            let fragments = drain(adapter.open(attempt(&base, request)).await?).await;
            assert_eq!(text_of(&fragments), "Hi");
        }
        let heads = heads.lock().map_err(|error| error.to_string())?;
        let sent: Vec<_> = heads.iter().map(|h| h.contains("anthropic-beta")).collect();
        assert_eq!(sent, betas);
    }
    Ok(())
}

#[tokio::test]
async fn only_an_undocumented_models_plain_refusal_is_resent_once(
) -> Result<(), Box<dyn std::error::Error>> {
    // The last column is the total after a second attempt: a model that
    // refuses both forms has taught the adapter nothing.
    for (name, status, body, first, second) in [
        ("claude-opus-6", 400, REFUSED, 2, 4),
        ("claude-opus-5-6", 400, REFUSED, 1, 2),
        ("claude-opus-6", 400, OVERFLOW, 1, 2),
        ("claude-opus-6", 401, REFUSED, 1, 2),
        ("claude-opus-6", 529, REFUSED, 1, 2),
    ] {
        let (base, heads) = serve_steps(vec![(
            status,
            "content-type: application/json\r\n",
            body.as_bytes().to_vec(),
        )])
        .await;
        let adapter = adapter(2);
        for expected in [first, second] {
            let refused = adapter.open(attempt(&base, updated(name))).await?;
            assert!(!matches!(refused, ProviderOpen::Streaming(_)));
            let seen = heads.lock().map(|heads| heads.len()).unwrap_or_default();
            assert_eq!(seen, expected, "{name} {status}");
        }
    }
    Ok(())
}
