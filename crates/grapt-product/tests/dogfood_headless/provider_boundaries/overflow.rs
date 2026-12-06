//! Provider-side context refusals trigger durable compaction and a rebuilt request.
use super::*;

#[test]
fn gemini_vertex_bedrock_and_vllm_overflow_triggers_auto_compaction(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let cases = [
        ("google", "google-gemini", "https://generativelanguage.googleapis.com/v1beta", "gemini-fixture",
         r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"The input token count (140000) exceeds the maximum number of tokens allowed (128000)."}} "#),
        ("google-vertex", "vertex-gemini", "https://aiplatform.googleapis.com/v1/projects/fixture/locations/global/publishers/google", "gemini-fixture",
         r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"The input token count (140000) exceeds the maximum number of tokens allowed (128000)."}} "#),
        ("amazon-bedrock", "bedrock-converse", "https://bedrock-runtime.us-east-1.amazonaws.com", "anthropic.claude-fixture",
         r#"{"message":"Input is too long for requested model."}"#),
        ("vllm", "openai-compatible", "https://vllm.example/v1", "local-fixture",
         r#"{"object":"error","message":"This model's maximum context length is 128000 tokens. However, you requested 0 output tokens and your prompt contains at least 140000 input tokens.","param":"input_tokens","code":400}"#),
    ];
    for (provider_id, family, endpoint, model, refusal) in cases {
        let root = root(family);
        let _cleanup = terminal_coordination::RootCleanup(root.clone());
        prepare(&root, 120_000);
        set_compaction(&root, value!({"server_side":false}));
        configure(&root, provider_id, family, endpoint, model)?;

        let provider = ProviderFixture::start(vec![
            reply(
                family,
                &format!(
                    "settled history{}",
                    "\n- quoted source material".repeat(640)
                ),
            )?,
            reply(family, "recent exchange")?,
            Script::Refused {
                status: 400,
                body: refusal,
            },
            reply(family, "## Objective\n- retain the settled history")?,
            reply(family, "rebuilt answer")?,
        ]);
        let mut child = spawn(&root, provider.address);
        let address = await_ready(&root, &mut child);
        let session = create(address);
        let (status, body) = request(
            address,
            "POST",
            &format!("/api/session/{session}/model"),
            &value!({"model":{"providerID":provider_id,"id":model}}).to_string(),
        );
        assert_eq!(status, 204, "{family}: {}", String::from_utf8_lossy(&body));
        let profile = root.to_str().ok_or("non-UTF-8 fixture directory")?;
        for text in [
            "first user message",
            "make one more refinement",
            "continue from the earlier answer",
        ] {
            let result = cli_continuity::cli(
                &root,
                &[
                    "run",
                    "--service",
                    profile,
                    "--session",
                    &session,
                    "--prompt",
                    text,
                    "--jsonl",
                ],
            );
            assert_eq!(
                result.code,
                Some(0),
                "{family}: {}; provider requests: {}",
                result.stderr,
                locked(&provider.bodies).len()
            );
        }
        let bodies = locked(&provider.bodies);
        assert_eq!(
            bodies.len(),
            5,
            "{family} did not make one summary and rebuild"
        );
        assert!(
            bodies[3].contains("Output exactly the Markdown structure"),
            "{family}: no summary issued"
        );
        assert!(
            bodies[3].contains("settled history"),
            "{family}: summary lost history"
        );
        assert!(
            bodies[4].contains("retain the settled history"),
            "{family}: rebuilt request lost summary"
        );
        if family == "openai-compatible" {
            let summary: Value = serde_json::from_str(&bodies[3])?;
            assert!(summary.get("tools").is_none());
            assert!(summary.get("tool_choice").is_none());
        }
        drop(bodies);
        let history = json(
            address,
            "GET",
            &format!("/api/session/{session}/message?order=asc"),
            "",
        );
        assert!(
            history.to_string().contains("rebuilt answer"),
            "{family}: {history}"
        );
        child.stop_after_witness(&root);
    }
    Ok(())
}

fn configure(
    root: &Path,
    provider_id: &str,
    family: &str,
    endpoint: &str,
    model: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let config_path = root.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path)?)?;
    config["provider"]["accounts"] = value!([{
        "id":provider_id,"route":"overflow-route","account":"fixture-account",
        "credential_version":"fixture-v1","policy_version":"fixture-v1",
        "protocol_family":family,"endpoint":endpoint,"credential":"overflow.credential",
        "discovery":"overflow-models.json"
    }]);
    fs::write(config_path, config.to_string())?;
    fs::write(root.join("overflow.credential"), "fixture-overflow-key")?;
    fs::write(
        root.join("overflow-models.json"),
        value!({"data":[{"id":model}]}).to_string(),
    )?;
    let catalog_path = root.join("model-catalog.json");
    let mut catalog: Value = serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog[provider_id] = value!({"id":provider_id,"models":{
        model:{"id":model,"name":"Overflow fixture","family":"fixture",
            "tool_call":true,"modalities":{"input":["text"],"output":["text"]},
            "limit":{"context":128000,"output":8192}}
    }});
    fs::write(catalog_path, catalog.to_string())?;
    Ok(())
}

fn reply(family: &str, text: &str) -> Result<Script, std::num::TryFromIntError> {
    match family {
        "openai-compatible" => {
            Ok(Route::Compatible.completed(Route::Compatible.text(value!(text))))
        }
        "bedrock-converse" => {
            let frames = [
                ("messageStart", value!({"role":"assistant"})),
                (
                    "contentBlockDelta",
                    value!({"contentBlockIndex":0,"delta":{"text":text}}),
                ),
                ("contentBlockStop", value!({"contentBlockIndex":0})),
                ("messageStop", value!({"stopReason":"end_turn"})),
                (
                    "metadata",
                    value!({"usage":{"inputTokens":1,"outputTokens":1,"totalTokens":2}}),
                ),
            ]
            .into_iter()
            .map(|(kind, body)| eventstream_frame(kind, body.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
            Ok(Script::RawChunks(frames))
        }
        _ => Ok(raw(vec![value!({
            "candidates":[{"content":{"role":"model","parts":[{"text":text}]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2},
        })])),
    }
}

/// AWS EventStream message with both CRCs, read by the native Bedrock transport.
fn eventstream_frame(kind: &str, body: String) -> Result<Vec<u8>, std::num::TryFromIntError> {
    fn crc(bytes: &[u8]) -> u32 {
        let mut word = !0u32;
        for byte in bytes {
            word ^= u32::from(*byte);
            for _ in 0..8 {
                word = (word >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(word & 1));
            }
        }
        !word
    }
    let mut headers = Vec::new();
    for (name, value) in [(":message-type", "event"), (":event-type", kind)] {
        headers.push(u8::try_from(name.len())?);
        headers.extend(name.as_bytes());
        headers.push(7);
        headers.extend(u16::try_from(value.len())?.to_be_bytes());
        headers.extend(value.as_bytes());
    }
    let mut bytes = Vec::new();
    bytes.extend(u32::try_from(16 + headers.len() + body.len())?.to_be_bytes());
    bytes.extend(u32::try_from(headers.len())?.to_be_bytes());
    bytes.extend(crc(&bytes).to_be_bytes());
    bytes.extend(headers);
    bytes.extend(body.as_bytes());
    bytes.extend(crc(&bytes).to_be_bytes());
    Ok(bytes)
}
