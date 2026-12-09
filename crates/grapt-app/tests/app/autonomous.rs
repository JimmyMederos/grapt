//! The shipped headless command and the compatible adapter cross the provider's HTTP wire.
use super::{provider_profile, text, Scratch, TestResult, APP};
use http_body_util::{channel::Channel, BodyExt, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fs, io};
use tokio::sync::mpsc;

const SCHEMA: &str = r#"{"type":"object","required":["count"],"properties":{"count":{"type":"integer","minimum":1}}}"#;
const MISMATCH: &str =
    r#"{"type":"object","required":["count"],"properties":{"count":{"type":"string"}}}"#;

#[tokio::test]
async fn file_attachments_and_schema_reach_the_provider() -> TestResult {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1", listener.local_addr()?);
    let (capture, mut requests) = mpsc::channel(8);
    let server = tokio::spawn(async move {
        let budget_calls = AtomicUsize::new(0);
        while let Ok((stream, _)) = listener.accept().await {
            let handler =
                hyper::service::service_fn(|request| respond(request, &capture, &budget_calls));
            let _served = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), handler)
                .await;
        }
    });
    tokio::task::spawn_blocking(move || exercise(endpoint)).await??;
    server.abort();

    let body = requests.try_recv()?;
    let messages = body["messages"]
        .as_array()
        .ok_or("provider messages missing")?;
    let user = messages
        .iter()
        .find(|message| message["role"] == "user")
        .ok_or("provider user message missing")?;
    let content = user["content"].to_string();
    for expected in [
        "first attachment: café",
        "second attachment",
        "single JSON value",
    ] {
        assert!(content.contains(expected), "{content}");
    }
    for _ in 0..3 {
        requests.try_recv()?;
    }
    let parent = requests.try_recv()?;
    assert!(parent["messages"].to_string().contains("Budget parent"));
    let child = requests.try_recv()?;
    assert!(child["messages"].to_string().contains("Budget child"));
    assert!(
        requests.try_recv().is_err(),
        "a refusal or exhausted budget reached the provider"
    );
    Ok(())
}

fn exercise(endpoint: String) -> TestResult {
    let scratch = Scratch::new()?;
    let profile = provider_profile(&scratch.0.join("profile"))?;
    let path = profile.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&path)?)?;
    config["provider"]["protocol_family"] = json!("openai-compatible");
    config["provider"]["endpoint"] = json!(&endpoint);
    fs::write(path, serde_json::to_vec(&config)?)?;
    fs::write(scratch.0.join("sample.txt"), "first attachment: café\n")?;
    fs::write(scratch.0.join("other.txt"), "second attachment\n")?;
    fs::write(scratch.0.join("schema.json"), MISMATCH)?;

    let service = text(&profile)?;
    let run = |prompt, flags: &[&str]| {
        let mut args = vec!["run", "--embedded", "--ephemeral", "--service", service];
        args.extend(["--product", APP, prompt]);
        args.extend_from_slice(flags);
        scratch.run(&args)
    };
    let mut flags = vec!["--output-schema", SCHEMA];
    flags.extend(["--file", "sample.txt", "-f", "other.txt"]);
    let (status, stdout, stderr) = run("Give the result.", &flags)?;
    assert!(status.success(), "{stderr}");
    assert_eq!(serde_json::from_str::<Value>(&stdout)?, json!({"count":2}));

    for (flags, diagnostic) in [
        (
            ["--output-schema", "schema.json"],
            "did not match --output-schema",
        ),
        (
            ["--output-schema", r#"{"type":"invalid"}"#],
            "invalid --output-schema",
        ),
        (
            [
                "--output-schema",
                r#"{"$schema":"http://json-schema.org/draft-07/schema#","prefixItems":[{"type":"integer"}]}"#,
            ],
            "incompatible with its dialect",
        ),
        (["--file", "absent.txt"], "cannot read absent.txt"),
        (["--max-budget-usd", "NaN"], "finite positive USD amount"),
    ] {
        let (status, stdout, stderr) = run("Give the result.", &flags)?;
        assert!(!status.success());
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains(diagnostic), "{stderr}");
    }
    for format in ["--json", "--jsonl"] {
        let (status, stdout, stderr) =
            run("Give the result.", &["--output-schema", SCHEMA, format])?;
        assert!(!status.success() && stdout.is_empty());
        assert!(
            stderr.contains("cannot be combined with --json or --jsonl"),
            "{stderr}"
        );
    }
    let flags = ["--max-budget-usd", "0.006", "--jsonl", "--auto"];
    assert_budget_stop(run("Budget probe", &flags)?)?;
    exercise_child(&scratch, &endpoint, &flags)
}

fn exercise_child(scratch: &Scratch, endpoint: &str, flags: &[&str]) -> TestResult {
    let profile = scratch.0.join("managed");
    let keystore = scratch.0.join("keystore");
    let key = scratch.0.join("fixture-key");
    fs::write(&key, "fixture-key\n")?;
    let mut login = scratch.command(std::path::Path::new(APP));
    login
        .env("GRAPT_TEST_KEYSTORE_DIR", &keystore)
        .stdin(Stdio::from(fs::File::open(&key)?))
        .args([
            "login",
            "custom",
            "--key-stdin",
            "--profile",
            text(&profile)?,
            "--base-url",
            endpoint,
            "--protocol",
            "chat",
            "--id",
            "openai",
            "--model",
            "gpt-5.6",
            "--context-window",
            "128000",
        ]);
    let (status, stdout, stderr) = scratch.finish(login)?;
    assert!(status.success(), "{stdout}{stderr}");

    let mut run = scratch.command(std::path::Path::new(APP));
    run.env("GRAPT_TEST_KEYSTORE_DIR", &keystore)
        .args([
            "run",
            "--embedded",
            "--service",
            text(&profile)?,
            "--product",
            APP,
            "Budget parent",
        ])
        .args(flags);
    assert_budget_stop(scratch.finish(run)?)
}

fn assert_budget_stop(
    (status, stdout, stderr): (std::process::ExitStatus, String, String),
) -> TestResult {
    assert!(!status.success(), "{stderr}");
    let outcome: Value =
        serde_json::from_str(stdout.lines().next_back().ok_or("budget outcome missing")?)?;
    assert_eq!(outcome["type"], "budget_exceeded", "{stderr}");
    assert!(
        outcome["message"].to_string().contains("$0.0088"),
        "{stderr}"
    );
    Ok(())
}

async fn respond(
    request: Request<Incoming>,
    capture: &mpsc::Sender<Value>,
    budget_calls: &AtomicUsize,
) -> TestResult<Response<Channel<Bytes, io::Error>>> {
    if request.method() == hyper::Method::GET {
        assert_eq!(request.uri().path(), "/v1/models");
        let inventory = json!({"data":[{
            "id": "gpt-5.6",
            "max_model_len": 128000,
            "supported_parameters": ["tools"],
            "input_modalities": ["text"],
            "output_modalities": ["text"]
        }]});
        return wire_response("application/json", [Bytes::from(inventory.to_string())]);
    }
    assert_eq!(request.method(), hyper::Method::POST);
    assert_eq!(request.uri().path(), "/v1/chat/completions");
    let bytes = Limited::new(request.into_body(), 128 * 1024)
        .collect()
        .await?
        .to_bytes();
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["model"], "gpt-5.6");
    if body["stream"] != true {
        let verified = json!({
            "id": "chatcmpl-fixture",
            "object": "chat.completion",
            "model": "gpt-5.6",
            "choices": [{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
        });
        return wire_response("application/json", [Bytes::from(verified.to_string())]);
    }
    let messages = body["messages"].to_string();
    let (delta, stop) = if messages.contains("Budget parent") && !messages.contains("call_budget") {
        (
            json!({"tool_calls":[{
                "index":0,"id":"call_budget","type":"function","function":{
                    "name":"subagent","arguments":r#"{"task":"Budget child"}"#
                }
            }]}),
            "tool_calls",
        )
    } else {
        let stop = if messages.contains("Budget probe")
            && budget_calls.fetch_add(1, Ordering::Relaxed) < 2
        {
            "length"
        } else {
            "stop"
        };
        (json!({"content":r#"{"count":2}"#}), stop)
    };
    capture.try_send(body)?;
    let first = format!(
        "data: {}",
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]})
    );
    let finish = format!(
        "data: {}",
        json!({"choices":[{"index":0,"delta":{},"finish_reason":stop}]})
    );
    let frames = [
        &first,
        &finish,
        r#"data: {"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":20,"total_tokens":1020,"prompt_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}}"#,
        "data: [DONE]",
    ];
    wire_response(
        "text/event-stream",
        frames.map(|frame| Bytes::from(format!("{frame}\n\n"))),
    )
}

fn wire_response<const N: usize>(
    content_type: &'static str,
    frames: [Bytes; N],
) -> TestResult<Response<Channel<Bytes, io::Error>>> {
    let (mut sender, body) = Channel::new(1);
    tokio::spawn(async move {
        for frame in frames {
            if sender.send_data(frame).await.is_err() {
                break;
            }
        }
    });
    Ok(Response::builder()
        .header("content-type", content_type)
        .body(body)?)
}
