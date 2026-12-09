use serde_json::{json, Value};
use std::collections::BTreeMap;

use super::{provider_profile, Scratch, TestResult, APP};

#[path = "../../../grapt-runtime/tests/support/provider_wire.rs"]
mod provider_wire;
use provider_wire::{Endpoint, WireReply};

#[derive(serde::Deserialize)]
struct Fixture {
    replies: BTreeMap<String, WireReply>,
    accounts: [Value; 2],
    scenarios: [[Vec<String>; 3]; 4],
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

fn assert_wire(endpoint: &Endpoint, count: usize, provider: &str, tier: Option<&str>) {
    let (path, account, model) = if provider == "openai" {
        ("/v1/responses", "provider", "gpt-5.6".to_owned())
    } else {
        (
            "/v1/chat/completions",
            provider,
            format!("fixture-{provider}"),
        )
    };
    let auth = format!("Bearer {account}-placeholder");
    let requests: Vec<_> = endpoint.requests.try_iter().collect();
    assert_eq!(requests.len(), count, "{requests:?}");
    for (head, body) in requests {
        assert_eq!(head.uri.path(), path);
        assert_eq!(head.headers["authorization"], auth.as_str());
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
    let fixture: Fixture = serde_json::from_str(include_str!("provider_wire_cases.json"))?;
    let accounts = fixture.accounts;
    let mut chain = Vec::new();
    for account in &accounts {
        let id = account["id"].as_str().ok_or("missing fixture provider")?;
        let model = format!("fixture-{id}");
        std::fs::write(
            dir.join(format!("{id}.credential")),
            format!("{id}-placeholder"),
        )?;
        std::fs::write(
            dir.join(format!("{id}.json")),
            json!({"data":[{"id":model,"max_model_len":128000}]}).to_string(),
        )?;
        chain.push(json!({"provider":id,"model":model}));
    }
    for plans in fixture.scenarios {
        let partial = plans[0].first().is_some_and(|name| name == "partial");
        let [a, b, c] = plans.each_ref().map(Vec::len);
        let [primary, secondary, third] = plans.map(|plan| {
            let replies = plan.iter().map(|name| fixture.replies[name].clone());
            runtime.block_on(Endpoint::bind(replies, fixture.replies["ok"].clone()))
        });
        let [primary, secondary, third] = [primary?, secondary?, third?];
        let bound = if c > 0 { 2 } else { 1 };
        let mut routes = accounts[..bound].to_vec();
        for (route, endpoint) in routes.iter_mut().zip([&secondary, &third]) {
            route["endpoint"] = json!(format!("{}/v1", endpoint.base));
        }
        config["provider"]["endpoint"] = json!(format!("{}/v1", primary.base));
        config["provider"]["supports_service_tier"] = json!(true);
        config["provider"]["accounts"] = json!(routes);
        config["fallback_chain"] = json!(chain[..bound]);
        if b > 0 {
            config["service_tier"] = json!("default");
        } else if let Some(config) = config.as_object_mut() {
            config.remove("service_tier");
        }
        std::fs::write(dir.join("grapt.jsonc"), config.to_string())?;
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
        let primary_tier = if c > 0 {
            Some("flex")
        } else {
            (b > 0).then_some("priority")
        };
        assert_wire(&primary, a, "openai", primary_tier);
        assert_wire(&secondary, b, "custom", None);
        assert_wire(&third, c, "third", Some("flex"));
        let producing = (b > 0).then_some(if c > 0 { "third" } else { "custom" });
        assert_history(&stdout, &stderr, partial, producing, c > 0)?;
    }
    Ok(())
}

fn assert_history(
    stdout: &str,
    stderr: &str,
    partial: bool,
    producing: Option<&str>,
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
    } else if let Some(provider) = producing {
        let answer = answer.ok_or("missing fallback answer")?;
        assert_eq!(
            answer["model"],
            json!({"providerID":provider,"id":format!("fixture-{provider}")}),
            "{answer}"
        );
        assert!(answer.to_string().contains("wire answer") && stderr.contains("provider-fallback"));
    }
    let has_compaction = rows.iter().any(|row| row["type"] == "compaction");
    assert_eq!(has_compaction, compacted, "{stdout}");
    Ok(())
}
