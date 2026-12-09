use serde_json::{json, Value};
use std::{collections::BTreeMap, fs};

use super::{provider_profile, Scratch, TestResult, APP};

#[path = "../../../grapt-runtime/tests/support/provider_wire.rs"]
mod provider_wire;
use provider_wire::{Endpoint, WireReply};

#[derive(serde::Deserialize)]
struct Fixture {
    replies: BTreeMap<String, WireReply>,
    accounts: [Value; 2],
    files: BTreeMap<String, String>,
    fallback: [Value; 2],
    scenarios: [[Vec<String>; 3]; 4],
}

fn assert_wire(endpoint: &Endpoint, count: usize, provider: &str, tier: Option<&str>) -> Value {
    let (account, model) = if provider == "openai" {
        ("provider", "gpt-5.6".to_owned())
    } else {
        (provider, format!("fixture-{provider}"))
    };
    let auth = format!("Bearer {account}-placeholder");
    let requests: Vec<_> = endpoint.requests.try_iter().collect();
    assert_eq!(requests.len(), count, "{requests:?}");
    let cache = requests
        .first()
        .map_or(Value::Null, |(_, body)| body["prompt_cache_key"].clone());
    let path = if provider == "custom" {
        "/v1/chat/completions"
    } else {
        "/v1/responses"
    };
    for (head, body) in requests {
        assert_eq!(head.uri.path(), path);
        assert_eq!(head.headers["authorization"], auth.as_str());
        assert_eq!(body["model"], model);
        assert_eq!(body["prompt_cache_key"], cache);
        assert_eq!(body.get("service_tier"), tier.map(Value::from).as_ref());
    }
    cache
}

#[test]
fn provider_fallback_respects_attempt_budget_model_compaction_and_partial_output() -> TestResult {
    let scratch = Scratch::new()?;
    let dir = provider_profile(&scratch.0.join("provider"))?;
    let settings = dir.join("service.conf");
    let config_text = fs::read_to_string(&settings)? + "prompt_cache_scope=project-key\n";
    fs::write(settings, config_text)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let mut config: Value = serde_json::from_slice(&fs::read(dir.join("grapt.jsonc"))?)?;
    let fixture: Fixture = serde_json::from_str(include_str!("provider_wire_cases.json"))?;
    config["provider"]["supports_service_tier"] = json!(true);
    for (name, contents) in fixture.files {
        fs::write(dir.join(name), contents)?;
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
        let mut routes = fixture.accounts[..bound].to_vec();
        let chat_tier = (b > 0 && c == 0).then_some("priority");
        routes[0]["supports_service_tier"] = json!(chat_tier.is_some());
        for (route, endpoint) in routes.iter_mut().zip([&secondary, &third]) {
            route["endpoint"] = json!(format!("{}/v1", endpoint.base));
        }
        config["provider"]["endpoint"] = json!(format!("{}/v1", primary.base));
        config["provider"]["accounts"] = json!(routes);
        config["fallback_chain"] = json!(fixture.fallback[..bound]);
        let mut command = scratch.command(APP.as_ref());
        command
            .env_remove("GRAPT_SERVICE_TIER")
            .args(["run", "--embedded", "--ephemeral", "--service"])
            .arg(&dir)
            .args(["--product", APP]);
        if b > 0 {
            config["service_tier"] = json!("default");
            command.env("GRAPT_SERVICE_TIER", "priority");
        } else if let Some(config) = config.as_object_mut() {
            config.remove("service_tier");
        }
        fs::write(dir.join("grapt.jsonc"), config.to_string())?;
        if c > 0 {
            command.args(["--service-tier", "flex"]);
        }
        command.args(["--jsonl", "hello"]);
        let (exit, stdout, stderr) = scratch.finish(command)?;
        assert_eq!(exit.success(), b > 0, "{stdout}{stderr}");
        let primary_tier = (c > 0).then_some("flex").or((b > 0).then_some("priority"));
        let primary_key = assert_wire(&primary, a, "openai", primary_tier);
        assert_wire(&secondary, b, "custom", chat_tier);
        let third_key = assert_wire(&third, c, "third", Some("flex"));
        assert!(c == 0 || (third_key.is_string() && third_key != primary_key));
        let producing = if c > 0 {
            Some("third")
        } else {
            chat_tier.map(|_| "custom")
        };
        assert_history(&stdout, &stderr, partial, producing)?;
    }
    Ok(())
}

fn assert_history(
    stdout: &str,
    stderr: &str,
    partial: bool,
    producing: Option<&str>,
) -> TestResult {
    let events: Vec<Value> = stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let rows: Vec<_> = events
        .iter()
        .filter_map(|event| event["data"].as_array())
        .flatten()
        .collect();
    let answer = rows.iter().rfind(|row| row["type"] == "assistant");
    if partial {
        let content = answer
            .and_then(|row| row["content"].as_array())
            .ok_or("missing partial content")?;
        for text in ["wire prefix", "wire partial"] {
            let found = content.iter().filter(|item| item["text"] == text).count();
            assert_eq!(found, 1, "{content:?}");
        }
        let statuses: Vec<_> = content
            .iter()
            .filter(|item| item["type"] == "tool")
            .map(|item| &item["state"]["status"])
            .collect();
        assert_eq!(statuses, [&json!("error")], "{content:?}");
    } else if let Some(provider) = producing {
        let answer = answer.ok_or("missing fallback answer")?;
        assert_eq!(
            answer["model"],
            json!({"providerID":provider,"id":format!("fixture-{provider}")}),
            "{answer}"
        );
        assert!(answer.to_string().contains("wire answer") && stderr.contains("provider-fallback"));
    }
    assert_eq!(
        rows.iter().any(|row| row["type"] == "compaction"),
        producing == Some("third"),
        "{stdout}"
    );
    Ok(())
}
