use serde_json::{json, Value};
use std::{collections::BTreeMap, fs};

use super::provider_wire::{Endpoint, WireReply};
use super::{embedded_run, provider_profile, runtime, text, Scratch, TestResult, APP};

#[derive(serde::Deserialize)]
struct Fixture {
    replies: BTreeMap<String, WireReply>,
    accounts: [Value; 2],
    files: BTreeMap<String, String>,
    fallback: [Value; 2],
    scenarios: [[Vec<String>; 3]; 4],
}

fn assert_wire(ep: &Endpoint, count: usize, prov: &str, tier: Option<&str>) -> Value {
    let (acct, model) = match prov {
        "openai" => ("provider", "gpt-5.6".to_owned()),
        _ => (prov, format!("fixture-{prov}")),
    };
    let auth = format!("Bearer {acct}-placeholder");
    let reqs: Vec<_> = ep.requests.try_iter().collect();
    assert_eq!(reqs.len(), count, "{reqs:?}");
    let cache = reqs
        .first()
        .map_or(Value::Null, |(_, b)| b["prompt_cache_key"].clone());
    let path = match prov {
        "custom" => "/v1/chat/completions",
        _ => "/v1/responses",
    };
    for (head, body) in reqs {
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
    let s = Scratch::new()?;
    let dir = provider_profile(&s.0.join("provider"))?;
    let conf = dir.join("service.conf");
    fs::write(
        &conf,
        fs::read_to_string(&conf)? + "prompt_cache_scope=project-key\n",
    )?;
    let rt = runtime()?;
    let mut cfg: Value = serde_json::from_slice(&fs::read(dir.join("grapt.jsonc"))?)?;
    let fx: Fixture = serde_json::from_str(include_str!("provider_wire_cases.json"))?;
    cfg["provider"]["supports_service_tier"] = json!(true);
    for (name, body) in fx.files {
        fs::write(dir.join(name), body)?;
    }
    for plans in fx.scenarios {
        let partial = plans[0].first().is_some_and(|n| n == "partial");
        let [a, b, c] = plans.each_ref().map(Vec::len);
        let [p1, p2, p3] = plans.map(|plan| {
            let rs = plan.iter().map(|n| fx.replies[n].clone());
            rt.block_on(Endpoint::bind(rs, fx.replies["ok"].clone()))
        });
        let [p1, p2, p3] = [p1?, p2?, p3?];
        let bound = if c > 0 { 2 } else { 1 };
        let mut routes = fx.accounts[..bound].to_vec();
        let chat_tier = (b > 0 && c == 0).then_some("priority");
        routes[0]["supports_service_tier"] = json!(chat_tier.is_some());
        for (route, ep) in routes.iter_mut().zip([&p2, &p3]) {
            route["endpoint"] = format!("{}/v1", ep.base).into();
        }
        cfg["provider"]["endpoint"] = format!("{}/v1", p1.base).into();
        cfg["provider"]["accounts"] = json!(routes);
        cfg["fallback_chain"] = json!(fx.fallback[..bound]);
        let mut cmd = s.command(APP.as_ref());
        cmd.env_remove("GRAPT_SERVICE_TIER");
        cmd.args(embedded_run(text(&dir)?, &["--ephemeral"]));
        if b > 0 {
            cfg["service_tier"] = json!("default");
            cmd.env("GRAPT_SERVICE_TIER", "priority");
        } else if let Some(obj) = cfg.as_object_mut() {
            obj.remove("service_tier");
        }
        fs::write(dir.join("grapt.jsonc"), cfg.to_string())?;
        if c > 0 {
            cmd.args(["--service-tier", "flex"]);
        }
        cmd.args(["--jsonl", "hello"]);
        let (exit, out, err) = s.finish(cmd)?;
        assert_eq!(exit.success(), b > 0, "{out}{err}");
        let t1 = (c > 0).then_some("flex").or((b > 0).then_some("priority"));
        let k1 = assert_wire(&p1, a, "openai", t1);
        assert_wire(&p2, b, "custom", chat_tier);
        let k3 = assert_wire(&p3, c, "third", Some("flex"));
        assert!(c == 0 || (k3.is_string() && k3 != k1));
        let prod = (c > 0).then_some("third").or(chat_tier.map(|_| "custom"));
        let mut rows = Vec::new();
        for line in out.lines() {
            let v: Value = serde_json::from_str(line)?;
            if let Some(arr) = v["data"].as_array() {
                rows.extend(arr.iter().cloned());
            }
        }
        let ans = rows.iter().rfind(|r| r["type"] == "assistant");
        if partial {
            let content = ans.and_then(|r| r["content"].as_array()).ok_or("partial")?;
            for txt in ["wire prefix", "wire partial"] {
                let n = content.iter().filter(|i| i["text"] == txt).count();
                assert_eq!(n, 1, "{content:?}");
            }
            let ts: Vec<_> = content
                .iter()
                .filter(|i| i["type"] == "tool")
                .map(|i| &i["state"]["status"])
                .collect();
            assert_eq!(ts, [&json!("error")], "{content:?}");
        } else if let Some(prov) = prod {
            let ans = ans.ok_or("fallback")?;
            let want = json!({"providerID": prov, "id": format!("fixture-{prov}")});
            assert_eq!(ans["model"], want, "{ans}");
            assert!(ans.to_string().contains("wire answer") && err.contains("provider-fallback"));
        }
        let compacted = rows.iter().any(|r| r["type"] == "compaction");
        assert_eq!(compacted, prod == Some("third"), "{out}");
    }
    Ok(())
}
