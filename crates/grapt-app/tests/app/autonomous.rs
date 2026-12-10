//! The shipped headless command and the compatible adapter cross the provider's HTTP wire.
use super::provider_wire::{Endpoint, WireReply};
use super::{embedded_run, expect_in, provider_profile, runtime, text, Scratch, TestResult};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs};

const SCHEMA: &str = r#"{"type":"object","required":["count"],"properties":{"count":{"type":"integer","minimum":1}}}"#;
const MISMATCH: &str =
    r#"{"type":"object","required":["count"],"properties":{"count":{"type":"string"}}}"#;
const DIALECT: &str =
    r#"{"$schema":"http://json-schema.org/draft-07/schema#","prefixItems":[{"type":"integer"}]}"#;

#[test]
fn file_attachments_and_schema_reach_the_provider() -> TestResult {
    let replies: BTreeMap<String, WireReply> =
        serde_json::from_str(include_str!("autonomous_replies.json"))?;
    let runtime = runtime()?;
    // The structured run, the mismatching schema, then the budget probe's two truncated steps.
    let script = ["stop", "stop", "length", "length"].map(|name| replies[name].clone());
    let endpoint = runtime.block_on(Endpoint::bind(script, replies["stop"].clone()))?;
    exercise(&format!("{}/v1", endpoint.base))?;

    let requests: Vec<_> = endpoint.requests.try_iter().collect();
    assert_eq!(requests.len(), 4, "an invalid input reached the provider");
    for (head, body) in &requests {
        assert_eq!(head.uri.path(), "/v1/chat/completions");
        assert_eq!(body["model"], "gpt-5.6");
    }
    let user = requests[0].1["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|message| message["role"] == "user"))
        .ok_or("provider user message missing")?;
    let content = user["content"].to_string();
    for expected in "first attachment: café|second attachment|single JSON value".split('|') {
        expect_in(&content, expected);
    }
    for (_, body) in &requests[2..] {
        expect_in(&body["messages"].to_string(), "Budget probe");
    }
    Ok(())
}

fn exercise(endpoint: &str) -> TestResult {
    let scratch = Scratch::new()?;
    let profile = provider_profile(&scratch.0.join("profile"))?;
    let path = profile.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&path)?)?;
    config["provider"]["protocol_family"] = json!("openai-compatible");
    config["provider"]["endpoint"] = json!(endpoint);
    fs::write(path, serde_json::to_vec(&config)?)?;
    fs::write(scratch.0.join("sample.txt"), "first attachment: café\n")?;
    fs::write(scratch.0.join("other.txt"), "second attachment\n")?;
    fs::write(scratch.0.join("schema.json"), MISMATCH)?;

    let service = text(&profile)?;
    let run = |prompt, flags: &[&str]| {
        let mut rest = vec!["--ephemeral", prompt];
        rest.extend_from_slice(flags);
        scratch.run(&embedded_run(service, &rest))
    };
    let flags = [
        "--output-schema",
        SCHEMA,
        "--file",
        "sample.txt",
        "-f",
        "other.txt",
    ];
    let (status, stdout, stderr) = run("Give the result.", &flags)?;
    assert!(status.success(), "{stderr}");
    assert_eq!(serde_json::from_str::<Value>(&stdout)?, json!({"count":2}));

    let schema = "--output-schema";
    for (flags, diagnostic) in [
        ([schema, "schema.json"], "did not match --output-schema"),
        ([schema, r#"{"type":"invalid"}"#], "invalid --output-schema"),
        ([schema, DIALECT], "incompatible with its dialect"),
        (["--file", "absent.txt"], "cannot read absent.txt"),
        (["--max-budget-usd", "NaN"], "finite positive USD amount"),
    ] {
        let (status, stdout, stderr) = run("Give the result.", &flags)?;
        assert!(!status.success() && stdout.is_empty(), "{stdout}");
        expect_in(&stderr, diagnostic);
    }
    for format in ["--json", "--jsonl"] {
        let (status, stdout, stderr) = run("Give the result.", &[schema, SCHEMA, format])?;
        assert!(!status.success() && stdout.is_empty());
        expect_in(&stderr, "cannot be combined with --json or --jsonl");
    }
    let (status, stdout, stderr) = run("Budget probe", &["--max-budget-usd", "0.006", "--jsonl"])?;
    assert!(!status.success(), "{stderr}");
    let outcome = stdout.lines().next_back().ok_or("budget outcome missing")?;
    let outcome: Value = serde_json::from_str(outcome)?;
    assert_eq!(outcome["type"], "budget_exceeded", "{stderr}");
    expect_in(&stderr, "$0.0088");
    Ok(())
}
