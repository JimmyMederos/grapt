//! A layered prefix closes the shared instructions before runtime facts, on
//! the routes whose provider caches an opening `developer` block apart.
use super::{body, bound, codex_hi, model, responses_hi, system, tool, user};
use crate::request::{
    BedrockConverseRequest, CodexInputItem, CohereChatRequest, GoogleGeminiRequest, InputMessage,
    MessageRole, OpenAiCompatibleRequest, ProviderRequest,
};
use crate::routes::request_fingerprint::{RequestDelta, RequestFingerprint};
use serde_json::{json, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn message(role: MessageRole, content: String) -> CodexInputItem {
    CodexInputItem::Message(InputMessage { role, content })
}

/// Two instructions, `session`'s runtime facts, a turn, an instruction
/// update and the next turn.
fn conversation(session: &str) -> Vec<CodexInputItem> {
    vec![
        system("base").into(),
        system("workspace").into(),
        message(
            MessageRole::RuntimeContext,
            format!("Working directory: /{session}\nSession ID: {session}"),
        ),
        user("first").into(),
        message(MessageRole::Assistant, "answer".into()),
        system("updated workspace").into(),
        user("second").into(),
    ]
}

fn responses(input: Vec<CodexInputItem>) -> Result<[ProviderRequest; 2], &'static str> {
    let mut requests = [
        responses_hi(vec![tool()], None),
        codex_hi(vec![tool()], None),
    ];
    for request in &mut requests {
        match request {
            ProviderRequest::OpenAiResponses(request) => request.input = input.clone(),
            ProviderRequest::ChatGptCodex(request) => request.input = input.clone(),
            _ => return Err("not a Responses request"),
        }
    }
    Ok(requests)
}

fn roles(body: &Value) -> Vec<&str> {
    let input = body["input"].as_array().into_iter().flatten();
    input.filter_map(|item| item["role"].as_str()).collect()
}

#[test]
fn responses_routes_share_the_developer_block_across_sessions() -> TestResult {
    let (one, two) = (
        responses(conversation("one"))?,
        responses(conversation("two"))?,
    );
    for (one, two) in one.iter().zip(&two) {
        let (first, second) = (body(one), body(two));
        assert_eq!(
            roles(&first),
            [
                "developer",
                "developer",
                "user",
                "user",
                "assistant",
                "developer",
                "user"
            ]
        );
        assert_eq!(first["tools"], second["tools"]);
        for index in [0, 1] {
            assert_eq!(first["input"][index], second["input"][index]);
        }
        assert_ne!(first["input"][2], second["input"][2]);
        let digest = |request, items| crate::prefix_digest(request, items);
        assert_eq!(digest(one, 2), digest(two, 2));
        assert_ne!(digest(one, 3), digest(two, 3));
        let of = |body| RequestFingerprint::of(body, &[], 0);
        let (first, second) = (of(&first).ok_or("one")?, of(&second).ok_or("two")?);
        assert_eq!(
            second.compare(&first),
            RequestDelta::InputChanged { index: 2 }
        );
    }
    Ok(())
}

#[test]
fn a_later_turn_extends_a_layered_request() -> TestResult {
    let whole = conversation("one");
    let earlier = responses(whole[..4].to_vec())?;
    let later = responses(whole.clone())?;
    for (earlier, later) in earlier.iter().zip(&later) {
        assert_eq!(
            crate::prefix_digest(earlier, 4),
            crate::prefix_digest(later, 4)
        );
        let of = |request| RequestFingerprint::of(&body(request), &[], 0);
        let (earlier, later) = (of(earlier).ok_or("earlier")?, of(later).ok_or("later")?);
        assert_eq!(later.compare(&earlier), RequestDelta::AppendOnly);
        // The runtime facts count with the instructions, the prompts do not.
        let update = json!({"role":"developer","content":"updated workspace"}).to_string();
        assert_eq!(
            later.instructions_bytes,
            earlier.instructions_bytes + update.len()
        );
        assert!(earlier.instructions_bytes > "Working directory: /one\nSession ID: one".len());
    }
    Ok(())
}

/// Runtime facts that change later keep the user's role they had, and never
/// make a developer block of a request that did not open with one.
#[test]
fn a_later_runtime_update_carries_no_instruction_authority() -> TestResult {
    let update = [
        system("new rules").into(),
        message(MessageRole::RuntimeContext, "new date".into()),
    ];
    let mut layered = conversation("one");
    layered.extend(update.clone());
    let mut older = vec![system("base").into(), user("first").into()];
    older.extend(update);
    for (input, expected) in [
        (layered, ["developer", "user"]),
        (older, ["system", "system"]),
    ] {
        for request in responses(input.clone())? {
            let sent = body(&request);
            assert_eq!(roles(&sent)[input.len() - 2..], expected, "{sent}");
            assert_eq!(sent["input"][input.len() - 1]["content"], "new date");
            assert_eq!(
                sent.to_string().contains("developer"),
                expected[0] == "developer"
            );
        }
    }
    Ok(())
}

/// An epoch begun before the layout has no runtime item, and its requests
/// keep the bytes they were cached under.
#[test]
fn an_unlayered_request_keeps_system_items() -> TestResult {
    let input = vec![
        system("base").into(),
        system("Session ID: one").into(),
        user("first").into(),
        system("update").into(),
    ];
    for request in responses(input)? {
        assert_eq!(
            body(&request)["input"].to_string(),
            json!([
                {"role":"system","content":"base"},
                {"role":"system","content":"Session ID: one"},
                {"role":"user","content":"first"},
                {"role":"system","content":"update"},
            ])
            .to_string()
        );
    }
    Ok(())
}

/// No other route is sent `developer`, and a runtime item reaching one reads
/// exactly as the System text it was before.
#[test]
fn other_routes_read_runtime_context_as_system() {
    let as_system: Vec<_> = conversation("one")
        .into_iter()
        .map(|item| match item {
            CodexInputItem::Message(message) if message.role == MessageRole::RuntimeContext => {
                system(&message.content).into()
            }
            item => item,
        })
        .collect();
    let requests = |messages: Vec<CodexInputItem>| {
        let anthropic = match super::anthropic_hi(vec![tool()], None) {
            ProviderRequest::AnthropicMessages(mut request) => {
                request.messages.clone_from(&messages);
                ProviderRequest::AnthropicMessages(request)
            }
            other => other,
        };
        [
            anthropic,
            ProviderRequest::OpenAiCompatible(OpenAiCompatibleRequest {
                reasoning_replay: crate::CompatibleReasoningReplay::None,
                prompt_cache: crate::CompatiblePromptCache::Off,
                model: model("openrouter", "some-model"),
                messages: messages.clone(),
                max_tokens: None,
                tools: vec![tool()],
                tool_choice: None,
                routing_session: None,
            }),
            ProviderRequest::BedrockConverse(BedrockConverseRequest {
                model: model("amazon-bedrock", "some-model"),
                messages: messages.clone(),
                max_tokens: bound(1024),
                tools: vec![tool()],
                tool_choice: None,
            }),
            ProviderRequest::GoogleGemini(GoogleGeminiRequest {
                model: model("google", "gemini-3"),
                messages: messages.clone(),
                max_tokens: None,
                tools: vec![tool()],
                tool_choice: None,
            }),
            ProviderRequest::CohereChat(CohereChatRequest {
                model: model("cohere", "command-a"),
                messages,
                max_tokens: None,
                tools: vec![tool()],
                tool_choice: None,
            }),
        ]
    };
    for (runtime, plain) in requests(conversation("one"))
        .iter()
        .zip(&requests(as_system))
    {
        let sent = body(runtime);
        assert_eq!(sent.to_string(), body(plain).to_string());
        assert!(!sent.to_string().contains("developer"), "{sent}");
        assert!(sent.to_string().contains("Session ID: one"), "{sent}");
    }
}
