use std::path::Path;

use hyper::StatusCode;
use serde_json::{json, Value};

use super::{provider_profile, Scratch, TestResult, APP};

#[path = "../../../grapt-runtime/tests/support/provider_wire.rs"]
mod provider_wire;
use provider_wire::{Endpoint, WireReply};

const CHAT: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"wire answer\"},\"finish_reason\":null}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\n",
    "data: [DONE]\n\n",
);
const PARTIAL: &str = concat!(
    "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"a\",\"delta\":\"wire prefix\"}\n\n",
    "data: {\"type\":\"response.output_text.done\"}\n\n",
    "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"item_1\",\"call_id\":\"call_fixture\",\"name\":\"read\"}}\n\n",
    "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"item_1\",\"delta\":\"{\\\"path\\\":\\\"loopback-read.txt\\\"}\"}\n\n",
    "data: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"item_1\"}\n\n",
    "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"b\",\"delta\":\"wire partial\"}\n\n",
);

#[derive(Clone, Copy)]
enum Reply {
    Success,
    Refuse(StatusCode),
    Wait,
    Seed,
    Overflow,
    Abort(&'static str),
}
use Reply::{Abort, Overflow, Refuse, Seed, Success, Wait};

fn reply(response: Reply) -> WireReply {
    let refused = r#"{"error":{"message":"fixture refused the request"}}"#;
    let (status, body) = match response {
        Success => (StatusCode::OK, CHAT),
        Seed => (StatusCode::OK, PARTIAL),
        Refuse(status) => (status, refused),
        Wait => (StatusCode::TOO_MANY_REQUESTS, refused),
        Overflow => (
            StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error","code":"context_length_exceeded"}}"#,
        ),
        Abort(body) => (StatusCode::OK, body),
    };
    WireReply {
        status,
        body,
        trailer: matches!(response, Seed)
            .then_some("data: {\"type\":\"response.completed\",\"response\":{}}\n\n"),
        retry_after: matches!(response, Wait).then_some("0"),
        disconnect: matches!(response, Abort(_)),
    }
}

fn configure_alternates(
    dir: &Path,
    config: &mut Value,
    primary: &Endpoint,
    alternates: &[(&str, &Endpoint)],
) -> TestResult {
    config["provider"]["endpoint"] = json!(format!("{}/v1", primary.base));
    let mut accounts = Vec::new();
    let mut chain = Vec::new();
    for (id, endpoint) in alternates {
        let credential = format!("{id}.credential");
        let discovery = format!("{id}.json");
        let model = format!("fixture-{id}");
        std::fs::write(dir.join(&credential), format!("{id}-placeholder"))?;
        std::fs::write(
            dir.join(&discovery),
            json!({"data":[{"id":model,"max_model_len":128000}]}).to_string(),
        )?;
        accounts.push(
            json!({"id":id,"route":id,"account":id,"credential_version":"fixture-v1",
            "policy_version":"fixture-policy","protocol_family":"openai-compatible",
            "credential":credential,"discovery":discovery,"endpoint":format!("{}/v1", endpoint.base),
            "supports_service_tier":*id == "third"}),
        );
        chain.push(json!({"provider":id,"model":model}));
    }
    config["provider"]["accounts"] = json!(accounts);
    config["fallback_chain"] = json!(chain);
    std::fs::write(dir.join("grapt.jsonc"), config.to_string())?;
    Ok(())
}

fn messages(output: &str) -> TestResult<Vec<Value>> {
    let mut messages = Vec::new();
    for line in output.lines() {
        let event: Value = serde_json::from_str(line)?;
        if let Some(rows) = event["data"].as_array() {
            messages.extend(rows.iter().cloned());
        }
    }
    Ok(messages)
}

fn assert_wire(
    endpoint: &Endpoint,
    count: usize,
    path: &str,
    auth: &str,
    model: &str,
    tier: Option<&str>,
) {
    let requests: Vec<_> = endpoint.requests.try_iter().collect();
    assert_eq!(requests.len(), count, "{requests:?}");
    for (head, body) in requests {
        assert_eq!(head.uri.path(), path);
        assert_eq!(head.headers["authorization"], auth);
        assert_eq!(body["model"], model);
        assert_eq!(body.get("service_tier"), tier.map(Value::from).as_ref());
    }
}

#[test]
fn provider_fallback_respects_attempt_budget_model_compaction_and_partial_output() -> TestResult {
    let scratch = Scratch::new()?;
    let dir = provider_profile(&scratch.0.join("provider"))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let mut config: Value = serde_json::from_slice(&std::fs::read(dir.join("grapt.jsonc"))?)?;
    let outage = Refuse(StatusCode::SERVICE_UNAVAILABLE);
    for (primary, secondary, third) in [
        (
            vec![Refuse(StatusCode::TOO_MANY_REQUESTS); 4],
            vec![Success],
            vec![],
        ),
        (vec![Refuse(StatusCode::UNAUTHORIZED)], vec![], vec![]),
        (vec![Abort(PARTIAL)], vec![], vec![]),
        (
            vec![Seed, Wait, Wait, Wait, outage],
            vec![Abort(""), outage],
            vec![Overflow, Success, Success],
        ),
    ] {
        let (a, b, c) = (primary.len(), secondary.len(), third.len());
        let partial = matches!(primary.first(), Some(Abort(_)));
        let primary = runtime.block_on(Endpoint::bind(primary, Success, reply))?;
        let secondary = runtime.block_on(Endpoint::bind(secondary, Success, reply))?;
        let third = runtime.block_on(Endpoint::bind(third, Success, reply))?;
        let mut alternates = vec![("custom", &secondary)];
        if c > 0 {
            alternates.push(("third", &third));
        }
        config["provider"]["supports_service_tier"] = json!(true);
        if b > 0 {
            config["service_tier"] = json!("default");
        } else if let Some(config) = config.as_object_mut() {
            config.remove("service_tier");
        }
        configure_alternates(&dir, &mut config, &primary, &alternates)?;
        let mut command = scratch.command(APP.as_ref());
        command
            .env_remove("GRAPT_SERVICE_TIER")
            .args(["run", "--embedded", "--ephemeral", "--service"])
            .arg(&dir)
            .args(["--product", APP]);
        if b > 0 {
            command.env("GRAPT_SERVICE_TIER", "priority");
        }
        if c > 0 {
            command.args(["--service-tier", "flex"]);
        }
        command.args(["--jsonl", "hello"]);
        let (exit, stdout, stderr) = scratch.finish(command)?;
        assert_eq!(exit.success(), b > 0, "{stdout}{stderr}");
        assert_wire(
            &primary,
            a,
            "/v1/responses",
            "Bearer provider-placeholder",
            "gpt-5.6",
            if c > 0 {
                Some("flex")
            } else {
                (b > 0).then_some("priority")
            },
        );
        assert_wire(
            &secondary,
            b,
            "/v1/chat/completions",
            "Bearer custom-placeholder",
            "fixture-custom",
            None,
        );
        assert_wire(
            &third,
            c,
            "/v1/chat/completions",
            "Bearer third-placeholder",
            "fixture-third",
            Some("flex"),
        );
        let producing = if c > 0 {
            Some(("third", "fixture-third"))
        } else {
            (b > 0).then_some(("custom", "fixture-custom"))
        };
        assert_history(&stdout, &stderr, partial, producing, c > 0)?;
    }
    Ok(())
}

fn assert_history(
    stdout: &str,
    stderr: &str,
    partial: bool,
    producing: Option<(&str, &str)>,
    compacted: bool,
) -> TestResult {
    let rows = messages(stdout)?;
    let answer = rows.iter().rfind(|row| row["type"] == "assistant");
    if partial {
        let content = answer
            .and_then(|row| row["content"].as_array())
            .ok_or("missing partial content")?;
        for text in ["wire prefix", "wire partial"] {
            let found = content.iter().filter(|item| item["text"] == text).count();
            assert_eq!(found, 1, "{content:?}");
        }
        let tools = content.iter().filter(|item| item["type"] == "tool");
        assert_eq!(tools.count(), 1, "{content:?}");
        assert!(
            content
                .iter()
                .any(|item| item["state"]["status"] == "error"),
            "{content:?}"
        );
    } else if let Some((provider, model)) = producing {
        let answer = answer.ok_or("missing fallback answer")?;
        assert_eq!(
            answer["model"],
            json!({"providerID":provider,"id":model}),
            "{answer}"
        );
        assert!(answer.to_string().contains("wire answer") && stderr.contains("provider-fallback"));
    }
    let has_compaction = rows.iter().any(|row| row["type"] == "compaction");
    assert_eq!(has_compaction, compacted, "{stdout}");
    Ok(())
}
