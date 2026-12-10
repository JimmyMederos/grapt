//! The shipped headless command and the compatible adapter cross the provider's HTTP wire.
use super::provider_wire::{Endpoint, WireReply};
use super::{embedded_run, expect_in, runtime, text, wire_profile, Scratch, TestResult};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs};

#[derive(serde::Deserialize)]
struct AutoFixture {
    replies: BTreeMap<String, WireReply>,
    schema: String,
    mismatch: String,
    bad: Vec<(Vec<String>, String)>,
}

#[test]
fn file_attachments_and_schema_reach_the_provider() -> TestResult {
    let fx: AutoFixture = serde_json::from_str(include_str!("autonomous_replies.json"))?;
    let script = ["stop", "stop", "length", "length"].map(|n| fx.replies[n].clone());
    let rt = runtime()?;
    let ep = rt.block_on(Endpoint::bind(script, fx.replies["stop"].clone()))?;
    let s = Scratch::new()?;
    let p = wire_profile(
        &s.0.join("profile"),
        &ep.base,
        Some("openai-compatible"),
        false,
    )?;
    fs::write(s.0.join("sample.txt"), "first attachment: café\n")?;
    fs::write(s.0.join("other.txt"), "second attachment\n")?;
    fs::write(s.0.join("schema.json"), &fx.mismatch)?;
    let svc = text(&p)?;
    let run = |prompt, flags: &[&str]| {
        let mut rest = vec!["--ephemeral", prompt];
        rest.extend_from_slice(flags);
        s.run(&embedded_run(svc, &rest))
    };
    let ok_args = [
        "--output-schema",
        &fx.schema,
        "--file",
        "sample.txt",
        "-f",
        "other.txt",
    ];
    let (st, out, err) = run("Give the result.", &ok_args)?;
    assert!(st.success(), "{err}");
    assert_eq!(serde_json::from_str::<Value>(&out)?, json!({"count":2}));
    for (flags, diag) in &fx.bad {
        let refs: Vec<_> = flags.iter().map(String::as_str).collect();
        let (st, out, err) = run("Give the result.", &refs)?;
        assert!(!st.success() && out.is_empty(), "{out}");
        expect_in(&err, diag);
    }
    let (st, out, err) = run("Budget probe", &["--max-budget-usd", "0.006", "--jsonl"])?;
    assert!(!st.success(), "{err}");
    let last: Value = serde_json::from_str(out.lines().next_back().ok_or("budget")?)?;
    assert_eq!(last["type"], "budget_exceeded", "{err}");
    expect_in(&err, "$0.0088");
    let reqs: Vec<_> = ep.requests.try_iter().collect();
    assert_eq!(reqs.len(), 4, "an invalid input reached the provider");
    for (head, body) in &reqs {
        assert_eq!(head.uri.path(), "/v1/chat/completions");
        assert_eq!(body["model"], "gpt-5.6");
    }
    let msgs = reqs[0].1["messages"].as_array().ok_or("messages")?;
    let content = msgs.iter().find(|m| m["role"] == "user").ok_or("user")?["content"].to_string();
    for expected in "first attachment: café|second attachment|single JSON value".split('|') {
        expect_in(&content, expected);
    }
    for (_, body) in &reqs[2..] {
        expect_in(&body["messages"].to_string(), "Budget probe");
    }
    Ok(())
}
