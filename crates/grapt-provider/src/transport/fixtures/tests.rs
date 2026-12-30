//! Wire witnesses: the real client, the real staging path, the real capacity
//! registry, real chunk boundaries.

use super::*;
use crate::fragment::{FinishReason, ProviderFailureClass};
use crate::test_clock::FixedClock;
use crate::ProviderRequest;

#[path = "renewal.rs"]
mod renewal;

#[path = "replay.rs"]
mod replay;

#[path = "timing.rs"]
mod timing;

#[path = "vertex_anthropic.rs"]
mod vertex_anthropic;

#[path = "inherited_chronology.rs"]
mod inherited_chronology;

#[path = "anthropic_usage.rs"]
mod anthropic_usage;

#[path = "routing_headers.rs"]
mod routing_headers;

#[path = "cohere.rs"]
mod cohere;
#[path = "usage_exhaustion.rs"]
mod usage_exhaustion;

fn anthropic_input(fixture: &Fixture, attempt: &str) -> AttemptInput {
    input(
        attempt,
        &fixture.base,
        ProtocolFamily::AnthropicMessages,
        anthropic_request(),
    )
}

fn compatible_input(fixture: &Fixture, attempt: &str) -> AttemptInput {
    input(
        attempt,
        &fixture.base,
        ProtocolFamily::OpenAiCompatible,
        compat_request(),
    )
}

async fn open_fixture(adapter: &ProviderAdapter, attempt: AttemptInput) -> ProviderOpen {
    adapter
        .open(attempt)
        .await
        .unwrap_or_else(|error| panic!("open: {error}"))
}

fn failure_of(fragments: &[AttemptFragment]) -> Option<ProviderFailureClass> {
    fragments.iter().find_map(|fragment| match fragment {
        AttemptFragment::ProviderFailure { class, .. } => Some(class.clone()),
        _ => None,
    })
}

// ---------------------------------------------------------------------------
// Each family, end to end over a socket
// ---------------------------------------------------------------------------

#[tokio::test]
async fn anthropic_streams_over_the_wire_with_its_own_headers() {
    let fixture = serve(200, &[], vec![claude_hi()]).await;

    let adapter = adapter(4);
    let open = open_fixture(&adapter, anthropic_input(&fixture, "att_anthropic")).await;
    let fragments = drain(open).await;
    assert_eq!(text_of(&fragments), "Hi");
    assert_eq!(finish_of(&fragments), Some(FinishReason::Stop));

    // Headers read off the WIRE, not off the builder that made them. This is
    // the difference between asserting the code and asserting the request.
    let head = fixture.request_head();
    assert!(
        head.contains("x-api-key: token-value-never-printed"),
        "Anthropic authenticates with x-api-key, not a bearer token: {head}"
    );
    assert!(
        !head.contains("authorization:"),
        "an Anthropic request must not also carry a bearer header: {head}"
    );
    assert!(
        head.contains("anthropic-version: 2023-06-01"),
        "the Messages API requires its version header: {head}"
    );
    assert!(head.contains("post /messages"), "wrong path: {head}");
}

#[tokio::test]
async fn marker_positions_and_lifetimes_are_distinct_from_message_edits() -> TestResult {
    use grapt_types::PromptCacheTtl::{FiveMinutes, OneHour};
    let fixture = serve(200, &[], vec![claude_hi()]).await;
    let (observer, samples) = crate::DispatchObserver::bounded(Arc::new(FixedClock(0)));
    let adapter = adapter(2).with_dispatch(observer);
    let mut prior = None;
    for (id, prefix_items, conversation) in [
        ("att_single", 1, OneHour),
        ("att_first", 1, OneHour),
        ("att_move", 3, OneHour),
        ("att_ttl", 3, FiveMinutes),
        ("att_append", 3, OneHour),
    ] {
        let mut attempt = anthropic_input(&fixture, id);
        let ProviderRequest::AnthropicMessages(chat) = &mut attempt.request else {
            return Err("route".into());
        };
        let mut answer = user("b");
        answer.role = crate::MessageRole::Assistant;
        chat.messages = vec![
            user("a").into(),
            crate::CodexInputItem::AssistantResponseStart,
            answer.into(),
            user("c").into(),
        ];
        if id == "att_single" {
            chat.messages.truncate(1);
        } else if id == "att_append" {
            let mut reply = user("d");
            reply.role = crate::MessageRole::Assistant;
            chat.messages.extend([
                crate::CodexInputItem::AssistantResponseStart,
                reply.into(),
                user("e").into(),
            ]);
        }
        chat.prompt_cache = crate::AnthropicPromptCache::StablePrefixWithAnchor {
            conversation,
            prefix_items,
        };
        let fragments = drain(open_fixture(&adapter, attempt).await).await;
        assert_eq!(finish_of(&fragments), Some(FinishReason::Stop));
        let body = fixture.body.lock().map_err(|_| "fixture body")?;
        let markers = body.matches(r#""cache_control""#).count();
        assert_eq!(markers, if id == "att_single" { 1 } else { 2 });
        let fp = samples.try_next()?.request.ok_or("request")?;
        if let Some(old) = &prior {
            use crate::RequestDelta::{AppendOnly, Identical};
            let append = matches!(id, "att_first" | "att_append");
            assert_eq!(fp.compare(old), if append { AppendOnly } else { Identical });
            assert!(fp.cache_control_changed(old));
            let changed = matches!(id, "att_ttl" | "att_append");
            assert_eq!(fp.cache_control_ttl_changed(old), changed);
            let cmp = fp
                .durable()
                .ok_or("new")?
                .compare(&old.durable().ok_or("old")?);
            assert_eq!(cmp.cache_control_ttl_changed, Some(changed));
        }
        prior = Some(fp);
    }
    Ok(())
}

#[tokio::test]
async fn a_compatible_endpoint_streams_and_carries_a_bearer_token(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = serve(
        200,
        &[],
        vec![sse(&[
            r#"{"error":null,"choices":[{"delta":{"content":"Grok"}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#,
        ])],
    )
    .await;
    let ProviderRequest::OpenAiCompatible(mut request) = compat_request() else {
        return Err("compatible request missing".into());
    };
    request.tool_choice = Some(crate::ToolChoice::Auto);
    let open = adapter(4)
        .open(input(
            "att_compat",
            &fixture.base,
            ProtocolFamily::OpenAiCompatible,
            ProviderRequest::OpenAiCompatible(request),
        ))
        .await?;
    let fragments = drain(open).await;
    assert_eq!(text_of(&fragments), "Grok");
    assert_eq!(finish_of(&fragments), Some(FinishReason::Stop));
    let usage = fragments
        .iter()
        .find_map(|fragment| match fragment {
            AttemptFragment::ProviderTerminal { usage, .. } => usage.as_ref(),
            _ => None,
        })
        .ok_or("the terminal did not carry trailing usage")?;
    assert_eq!(usage.total().value(), Some(4));

    let head = fixture.head.lock().map_err(|_| "fixture head lock")?;
    assert!(head.contains("authorization: bearer token-value-never-printed"));
    assert!(
        head.contains("post /chat/completions"),
        "wrong path: {head}"
    );
    assert!(!head.contains("anthropic-version"), "{head}");
    let body: serde_json::Value =
        serde_json::from_str(&fixture.body.lock().map_err(|_| "fixture body lock")?)?;
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert!(body.get("tools").is_none());
    assert!(body.get("tool_choice").is_none());
    Ok(())
}

#[tokio::test]
async fn the_openai_responses_route_streams_and_posts_to_responses(
) -> Result<(), Box<dyn std::error::Error>> {
    let terminal = serde_json::json!({
        "type":"response.completed",
        "response":{"output":[{"type":"message","content":[{"type":"output_text","text":"p".repeat(350 * 1024)}]}]},
    }).to_string();
    let wire = sse(&[
        r#"{"type":"response.output_text.delta","delta":"ok"}"#,
        &terminal,
    ]);
    let fixture = serve(200, &[], wire.chunks(8191).map(<[u8]>::to_vec).collect()).await;
    let open = adapter(4)
        .open(input(
            "att_responses",
            &fixture.base,
            ProtocolFamily::OpenAiResponses,
            responses_request(),
        ))
        .await?;
    let fragments = drain(open).await;
    assert_eq!(text_of(&fragments), "ok");
    assert_eq!(finish_of(&fragments), Some(FinishReason::Stop));

    // The public Responses route must keep ChatGPT account and routing headers private.
    let head = fixture.head.lock().map_err(|_| "fixture head lock")?;
    assert!(head.contains("post /responses"), "wrong path: {head}");
    for header in [
        "chatgpt-account-id",
        "originator",
        "thread-id",
        "x-client-request-id",
        "\r\nversion:",
    ] {
        assert!(!head.contains(header), "{head}");
    }
    Ok(())
}

/// The actual HTTP header follows the session cache-affinity wire shape in
/// `codex-api/src/requests/headers.rs::build_session_headers` at bb64b894.
#[tokio::test]
async fn the_codex_route_names_its_session_for_cache_affinity() {
    let key = match crate::PromptCacheKey::try_new("0123456789abcdef".to_owned()) {
        Ok(key) => key,
        Err(error) => panic!("cache key: {error}"),
    };
    for (cache, expected) in [(Some(key), true), (None, false)] {
        let fixture = serve(
            200,
            &[],
            vec![sse(&[r#"{"type":"response.completed","response":{}}"#])],
        )
        .await;
        let request = crate::request::ProviderRequest::ChatGptCodex(crate::ChatGptCodexRequest {
            model: model("openai", "gpt-5"),
            input: vec![user("Hello").into()],
            prompt_cache_key: cache,
            tools: Vec::new(),
            web_search: None,
            tool_choice: None,
            reasoning: Default::default(),
            turn: Default::default(),
        });
        let open = match adapter(4)
            .open(input(
                "att_codex_affinity",
                &fixture.base,
                ProtocolFamily::ChatGptCodex,
                request,
            ))
            .await
        {
            Ok(open) => open,
            Err(error) => panic!("open: {error}"),
        };
        let _ = drain(open).await;
        let head = fixture.request_head();
        assert_eq!(
            head.contains("session-id: 0123456789abcdef"),
            expected,
            "{head}"
        );
        assert!(!head.contains("session_id:"), "{head}");
        assert!(head.contains("originator: secode\r\n"), "{head}"); // grapt-rename: keep
        assert!(
            head.contains(&format!(
                "version: {}\r\n",
                grapt_types::CODEX_COMPATIBILITY_VERSION
            )),
            "{head}"
        );
        assert!(
            head.contains("user-agent: secode-fixture/0.1\r\n"),
            "{head}"
        );
    }
}

// ---------------------------------------------------------------------------
// Chunk boundaries on the shared routes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_character_split_across_transport_chunks_survives() {
    // "é" is two bytes; the fixture writes them in separate chunks, so a
    // decoder calling from_utf8 per chunk reports malformed
    // provider output on an ordinary transport event.
    let payload = sse(&[
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text"}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"café"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_stop"}"#,
    ]);
    let split = payload
        .iter()
        .position(|byte| *byte == 0xC3)
        .unwrap_or(payload.len() / 2)
        + 1;
    let (first, second) = payload.split_at(split);

    let fixture = serve(200, &[], vec![first.to_vec(), second.to_vec()]).await;
    let adapter = adapter(2);
    let open = open_fixture(&adapter, anthropic_input(&fixture, "att_split")).await;
    let fragments = drain(open).await;
    assert_eq!(
        text_of(&fragments),
        "café",
        "a code point split across chunks must be carried, not refused"
    );
    assert_eq!(failure_of(&fragments), None);
}

#[tokio::test]
async fn crlf_framed_events_are_decoded_over_the_wire() {
    // A standards-valid `\r\n\r\n` delimiter must frame on a shared route.
    let mut payload = String::new();
    payload.push_str("data: {\"choices\":[{\"delta\":{\"content\":\"crlf\"}}]}\r\n\r\n");
    payload.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\r\n\r\n");

    let fixture = serve(200, &[], vec![payload.into_bytes()]).await;
    let adapter = adapter(2);
    let open = open_fixture(&adapter, compatible_input(&fixture, "att_crlf")).await;
    let fragments = drain(open).await;
    assert_eq!(text_of(&fragments), "crlf");
    assert_eq!(finish_of(&fragments), Some(FinishReason::Stop));
}

// ---------------------------------------------------------------------------
// Status classification and rate-limit metadata
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_429_carries_its_retry_after_and_stays_retryable() {
    let fixture = serve(429, &[("retry-after", "17")], Vec::new()).await;
    let adapter = adapter(2);
    let open = open_fixture(&adapter, anthropic_input(&fixture, "att_429")).await;
    let fragments = drain(open).await;
    match failure_of(&fragments) {
        Some(ProviderFailureClass::RateLimit { retry_after }) => {
            assert_eq!(
                retry_after,
                Some(Duration::from_secs(17)),
                "the provider's own delay must reach the retry policy"
            );
        }
        other => panic!("a 429 must be a rate limit carrying its delay: {other:?}"),
    }
    // The slot must be free: a pre-stream failure that leaked capacity would
    // starve the adapter after a handful of rate limits.
    assert_eq!(adapter.active_len(), 0);
}

#[tokio::test]
async fn a_401_is_terminal_and_no_stream_is_opened() {
    let fixture = serve(401, &[], Vec::new()).await;
    let adapter = adapter(2);
    let open = open_fixture(&adapter, compatible_input(&fixture, "att_401")).await;
    let fragments = drain(open).await;
    let class = match failure_of(&fragments) {
        Some(class) => class,
        None => panic!("a 401 must produce a failure"),
    };
    assert_eq!(class, ProviderFailureClass::Authentication);
    assert!(
        !class.is_retryable(),
        "a rejected credential must not be retried; refresh belongs to the credential owner"
    );
    assert_eq!(adapter.active_len(), 0);
}

#[tokio::test]
async fn an_error_body_reaches_the_failure_only_after_masking() {
    // A refusal states the vendor's reason, never the credential or another
    // secret-shaped value the body echoes.
    let fixture = serve(
        403,
        &[],
        vec![b"{\"error\":{\"message\":\"account is suspended for token-value-never-printed; Authorization: Bearer echoed-bearer sk-echoed-key\"}}".to_vec()],
    )
    .await;
    let adapter = adapter(2);
    let open = open_fixture(&adapter, anthropic_input(&fixture, "att_body")).await;
    let fragments = drain(open).await;
    let message = fragments.iter().find_map(|fragment| match fragment {
        AttemptFragment::ProviderFailure { message, .. } => Some(message.clone()),
        _ => None,
    });
    let message = match message {
        Some(message) => message,
        None => panic!("a 403 must produce a failure"),
    };
    assert!(message.contains("account is suspended"), "{message}");
    for secret in ["token-value", "echoed-bearer", "sk-echoed-key"] {
        assert!(
            !message.contains(secret),
            "{secret} reached the failure: {message}"
        );
    }
}

#[tokio::test]
async fn a_refusal_keeps_only_the_vendors_machine_words() {
    // The volatile refusal diagnostic carries the status and the vendor's
    // error type and code, each only as a known word; a secret in the code
    // becomes `unlisted`, and the message, which echoes it too, reaches
    // neither the diagnostic nor the durable failure.
    let fixture = serve(
        400,
        &[],
        vec![br#"{"type":"error","error":{"type":"invalid_request_error","code":"sk-secret-xyz","message":"key sk-secret-xyz is bad"}}"#.to_vec()],
    )
    .await;
    let (observer, samples) = crate::DispatchObserver::bounded(std::sync::Arc::new(FixedClock(0)));
    let adapter = adapter(2).with_dispatch(observer);
    let open = open_fixture(&adapter, anthropic_input(&fixture, "att_refused")).await;
    let fragments = drain(open).await;
    let refusal = match samples.try_next_refusal() {
        Ok(refusal) => refusal,
        Err(error) => panic!("a 400 must be reported as a refusal: {error}"),
    };
    assert_eq!(refusal.attempt.as_str(), "att_refused");
    assert_eq!(refusal.status, 400);
    assert_eq!(
        refusal.error_type.as_ref().map(crate::VendorCode::as_str),
        Some("invalid_request_error")
    );
    assert_eq!(
        refusal.error_code.as_ref().map(crate::VendorCode::as_str),
        Some("unlisted")
    );
    assert!(!format!("{refusal:?}").contains("sk-secret"), "{refusal:?}");
    assert!(
        !format!("{fragments:?}").contains("sk-secret"),
        "the error body must not travel into the failure"
    );
}

// ---------------------------------------------------------------------------
// Capacity, cancellation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dropping_a_live_stream_releases_its_slot() {
    // Cancellation, as the runtime performs it: the supervisor drops the
    // reader. Nothing else is called, so release must be a Drop obligation.
    let fixture = serve(
        200,
        &[],
        vec![sse(&[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}"#,
        ])],
    )
    .await;

    let adapter = adapter(1);
    let open = open_fixture(&adapter, anthropic_input(&fixture, "att_cancel")).await;
    let mut stream = match open {
        ProviderOpen::Streaming(stream) => stream,
        ProviderOpen::Failed(fragment) | ProviderOpen::FailedWithDetail { fragment, .. } => {
            panic!("expected a stream: {fragment:?}")
        }
    };
    // Read one fragment so the stream is genuinely live and mid-response.
    let _ = stream.next_fragment().await;
    assert_eq!(adapter.active_len(), 1, "held while the stream is running");

    drop(stream);
    assert_eq!(
        adapter.active_len(),
        0,
        "an abandoned stream must free its slot without a call the caller could forget"
    );

    // And the capacity is genuinely reusable afterwards.
    let reopened = adapter
        .open(anthropic_input(&fixture, "att_cancel_2"))
        .await;
    assert!(reopened.is_ok(), "the freed slot must be reusable");
}

#[tokio::test]
async fn one_attempt_id_cannot_open_two_concurrent_streams() {
    // Contract rule 1, on the general adapter: one PhysicalAttempt performs
    // exactly one provider stream call.
    let fixture = serve(200, &[], vec![sse(&[r#"{"type":"ping"}"#])]).await;
    let adapter = adapter(4);
    let first = adapter.open(anthropic_input(&fixture, "att_dup")).await;
    let _held = match first {
        Ok(ProviderOpen::Streaming(stream)) => stream,
        other => panic!("expected a live stream: {other:?}"),
    };
    let second = adapter.open(anthropic_input(&fixture, "att_dup")).await;
    assert!(
        second.is_err(),
        "a second concurrent stream under one attempt id must be refused"
    );
}

#[tokio::test]
async fn a_request_whose_family_disagrees_with_its_endpoint_is_refused_before_any_byte() {
    let fixture = serve(200, &[], vec![sse(&[r#"{"type":"message_stop"}"#])]).await;
    let adapter = adapter(2);

    // An Anthropic body against an endpoint bound to the compatible family.
    let mut mismatched = input(
        "att_mismatch",
        &fixture.base,
        ProtocolFamily::OpenAiCompatible,
        anthropic_request(),
    );
    // The lease placement follows the endpoint's family; the request's does not.
    mismatched.request = anthropic_request();

    let refused = adapter.open(mismatched).await;
    assert!(
        refused.is_err(),
        "an Anthropic body must not be posted to a chat-completions path"
    );
    assert_eq!(
        fixture.requests.load(Ordering::SeqCst),
        0,
        "the refusal must happen before any byte leaves"
    );
    assert_eq!(adapter.active_len(), 0, "and must not leak the slot");
}

#[tokio::test]
async fn scc_http_overflow_code_reaches_the_live_adapter_and_large_errors_refuse_classification() {
    for oversized in [false, true] {
        let body = serde_json::json!({"error":{"code":"context_length_exceeded","message":if oversized {"x".repeat(16384)} else {"SCC_PRIVATE".to_owned()}}}).to_string();
        let fixture = serve(400, &[], vec![body.into_bytes()]).await;
        let adapter = adapter(2);
        let open = adapter
            .open(compatible_input(&fixture, "att_scc_http"))
            .await
            .unwrap_or_else(|error| panic!("fixture open failed: {error}"));
        let fragments = drain(open).await;
        let classified = fragments.iter().find_map(|fragment| match fragment {
            AttemptFragment::ProviderFailure { classification, .. } => *classification,
            _ => None,
        });
        assert_eq!(
            classified,
            if oversized {
                None
            } else {
                Some(crate::FailureClassification::ContextOverflow)
            }
        );
        assert_eq!(format!("{fragments:?}").contains("SCC_PRIVATE"), !oversized);
        assert_eq!(adapter.active_len(), 0);
    }
}

#[path = "turn_tests.rs"]
mod turn_tests;

#[path = "capture.rs"]
mod capture;

#[path = "error_text.rs"]
mod error_text;

#[path = "terminal_usage.rs"]
mod terminal_usage;

#[path = "origin_binding.rs"]
mod origin_binding;

#[path = "watsonx.rs"]
mod watsonx;

#[cfg(feature = "loopback-testkit")]
#[path = "cloudflare.rs"]
mod cloudflare;

#[tokio::test]
async fn default_failure_text_masks_every_basic_scheme_case() {
    for (scheme, token) in [
        ("Basic", "dXNlcjpwYXNz"),
        ("basic", "dXNlcjpwYXNz"),
        ("BASIC", "dXNlcjpwYXNz"),
        ("Basic", "YTpi"),
        ("basic", "YTpi"),
        ("BASIC", "YTpi"),
        ("basic", "ajph"),
    ] {
        let body = format!(
            "credential rejected; send {scheme} {token} to retry; Basic authentication; Basic auth"
        );
        let fixture = serve(403, &[], vec![body.into_bytes()]).await;
        let adapter = adapter(2);
        let opened = adapter
            .open(anthropic_input(&fixture, "att_basic_case"))
            .await
            .unwrap_or_else(|error| panic!("open: {error}"));
        let fragments = drain(opened).await;
        let message = fragments
            .iter()
            .find_map(|fragment| match fragment {
                AttemptFragment::ProviderFailure { message, .. } => Some(message),
                _ => None,
            })
            .unwrap_or_else(|| panic!("a 403 must produce a failure"));
        assert!(
            message.contains("credential rejected"),
            "the refusal reason was lost"
        );
        assert!(message.contains("Basic authentication"));
        assert!(message.contains("Basic auth"));
        assert!(
            !message.contains(token),
            "encoded credentials reached the default failure text for {scheme}"
        );
    }
}

#[tokio::test]
async fn compatible_wire_classifies_numeric_failures_for_retry(
) -> Result<(), Box<dyn std::error::Error>> {
    for code in [429, 502, 503] {
        let error = serde_json::json!({"error":{"code":code}}).to_string();
        let fixture = serve(200, &[], vec![sse(&[&error])]).await;
        let fragments = drain(
            adapter(1)
                .open(compatible_input(&fixture, "compat-numeric"))
                .await?,
        )
        .await;
        assert!(
            matches!(fragments.last(), Some(AttemptFragment::ProviderFailure { class, .. })
            if (code == 429 && matches!(class, ProviderFailureClass::RateLimit { .. }))
                || (code != 429 && matches!(class, ProviderFailureClass::ProviderInternal { .. })))
        );
    }
    Ok(())
}

#[tokio::test]
async fn compatible_indexless_deltas_dispatch_only_on_a_complete_finish(
) -> Result<(), Box<dyn std::error::Error>> {
    use FinishReason::{ContentFilter, Error, Length, Stop, ToolCalls, Unknown};
    for (reason, expected_finish) in [
        ("length", Length),
        ("content_filter", ContentFilter),
        ("provider_timeout", Unknown),
        ("abort", Error),
        ("tool_calls", ToolCalls),
        ("function_call", ToolCalls),
        ("stop", ToolCalls),
        ("eos", ToolCalls),
        ("end_turn", ToolCalls),
    ] {
        let first = r#"{"choices":[{"delta":{"tool_calls":[{"id":"call_fixture","function":{"name":"lookup","arguments":"{\"query\":"}}]}}]}"#;
        let last =
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"\"fixture\"}"}}]}}]}"#;
        let second = r#"{"choices":[{"delta":{"tool_calls":[{"id":"call_followup","function":{"name":"lookup","arguments":"{\"query\":"}}]}}]}"#;
        let repeated = r#"{"choices":[{"delta":{"tool_calls":[{"id":"call_followup","function":{"arguments":"\"other\"}"}}]}}]}"#;
        let finish = serde_json::json!({"choices":[{"finish_reason":reason}]}).to_string();
        let chunks = [first, last, second, repeated, &finish].map(|frame| sse(&[frame]));
        let fixture = serve(200, &[], Vec::from(chunks)).await;
        let fragments = drain(
            adapter(1)
                .open(compatible_input(&fixture, "compat-indexless"))
                .await?,
        )
        .await;
        let called: Vec<_> = fragments
            .iter()
            .filter_map(|fragment| match fragment {
                AttemptFragment::ToolCalled { call, input, .. } => {
                    Some((call.as_str(), input.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(finish_of(&fragments), Some(expected_finish), "{reason}");
        let expected_calls: &[(&str, &str)] = match expected_finish {
            ToolCalls => &[
                ("call_fixture", r#"{"query":"fixture"}"#),
                ("call_followup", r#"{"query":"other"}"#),
            ],
            Stop | Length | ContentFilter | Unknown | Error => &[],
        };
        assert_eq!(called, expected_calls, "{reason}");
    }
    Ok(())
}
