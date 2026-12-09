use std::convert::Infallible;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};

use super::{provider_profile, text, Scratch, TestResult, APP};

const RESPONSES: &str = concat!(
    "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"answer\",\"delta\":\"wire answer\"}\n\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2,\"total_tokens\":3}}}\n\n",
);
const CHAT: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"wire answer\"},\"finish_reason\":null}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\n",
    "data: [DONE]\n\n",
);

struct Observation {
    path: String,
    authorization: Option<String>,
    json: Value,
}

struct Endpoint {
    base: String,
    requests: std::sync::mpsc::Receiver<Observation>,
}

impl Endpoint {
    fn bind(runtime: &tokio::runtime::Runtime, status: hyper::StatusCode) -> TestResult<Self> {
        let (seen, requests) = std::sync::mpsc::sync_channel(16);
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let base = format!("http://{}/v1", listener.local_addr()?);
        runtime.spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let seen = seen.clone();
                let service = service_fn(move |request: Request<Incoming>| {
                    let seen = seen.clone();
                    async move {
                        let (head, body) = request.into_parts();
                        let path = head.uri.path().to_owned();
                        let authorization = head
                            .headers
                            .get(hyper::header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned);
                        let chat = path.ends_with("/chat/completions");
                        let payload = body.collect().await.map(|body| body.to_bytes()).ok();
                        if let Some(json) = payload
                            .as_ref()
                            .and_then(|bytes| serde_json::from_slice(bytes).ok())
                        {
                            let _ = seen.try_send(Observation {
                                path,
                                authorization,
                                json,
                            });
                        }
                        Ok::<_, Infallible>(reply(status, chat))
                    }
                });
                tokio::spawn(async move {
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(socket), service)
                        .await;
                });
            }
        });
        Ok(Self { base, requests })
    }
}

fn reply(status: hyper::StatusCode, chat: bool) -> Response<Full<Bytes>> {
    let body = if status.is_success() {
        if chat {
            CHAT
        } else {
            RESPONSES
        }
    } else {
        r#"{"error":{"message":"fixture refused the request"}}"#
    };
    let mut response = Response::new(Full::new(Bytes::from_static(body.as_bytes())));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    let content_type = if status.is_success() {
        "text/event-stream"
    } else {
        "application/json"
    };
    headers.insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static(content_type),
    );
    headers.insert(
        hyper::header::TRANSFER_ENCODING,
        hyper::header::HeaderValue::from_static("chunked"),
    );
    if status == hyper::StatusCode::TOO_MANY_REQUESTS {
        headers.insert(
            hyper::header::RETRY_AFTER,
            hyper::header::HeaderValue::from_static("0"),
        );
    }
    response
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
}

#[test]
fn sends_service_tier_over_responses_and_chat_and_omits_it_by_default() -> TestResult {
    let scratch = Scratch::new()?;
    let profile = provider_profile(&scratch.0.join("provider"))?;
    let runtime = runtime()?;
    let endpoint = Endpoint::bind(&runtime, hyper::StatusCode::OK)?;
    let config = profile.join("grapt.jsonc");
    let base: Value = serde_json::from_slice(&std::fs::read(&config)?)?;

    for (family, path) in [
        ("openai-responses", "/v1/responses"),
        ("openai-compatible", "/v1/chat/completions"),
    ] {
        for (config_tier, env_tier, cli_tier, expected) in [
            (None, None, None, None),
            (Some("priority"), None, None, Some("priority")),
            (Some("default"), Some("flex"), None, Some("flex")),
            (Some("default"), Some("auto"), Some("flex"), Some("flex")),
        ] {
            let mut document = base.clone();
            document["provider"]["endpoint"] = json!(endpoint.base);
            document["provider"]["protocol_family"] = json!(family);
            if family == "openai-compatible" {
                document["provider"]["id"] = json!("custom");
            }
            if let Some(tier) = config_tier {
                document["service_tier"] = json!(tier);
            }
            std::fs::write(&config, serde_json::to_vec(&document)?)?;
            let mut command = scratch.command(APP.as_ref());
            command.args([
                "run",
                "--embedded",
                "--ephemeral",
                "--service",
                text(&profile)?,
                "--product",
                APP,
            ]);
            command.env_remove("GRAPT_SERVICE_TIER");
            if let Some(tier) = env_tier {
                command.env("GRAPT_SERVICE_TIER", tier);
            }
            if let Some(tier) = cli_tier {
                command.args(["--service-tier", tier]);
            }
            command.arg("hello");
            let (status, stdout, stderr) = scratch.finish(command)?;
            assert!(status.success(), "{family}: {stdout}{stderr}");
            assert!(stdout.contains("wire answer"), "{family}: {stdout}{stderr}");
            let observed = endpoint.requests.try_recv()?;
            assert_eq!(observed.path, path);
            assert_eq!(
                observed.json.get("service_tier"),
                expected.map(Value::from).as_ref()
            );
        }
    }
    Ok(())
}

#[test]
fn provider_fallback_routes_exhausted_429_and_503_but_stops_at_401() -> TestResult {
    use hyper::StatusCode;

    let scratch = Scratch::new()?;
    let profile = provider_profile(&scratch.0.join("provider"))?;
    let runtime = runtime()?;
    let config = profile.join("grapt.jsonc");
    let mut document: Value = serde_json::from_slice(&std::fs::read(&config)?)?;
    std::fs::write(
        profile.join("secondary.credential"),
        "secondary-placeholder",
    )?;
    std::fs::write(
        profile.join("secondary-models.json"),
        r#"{"data":[{"id":"fixture-secondary","max_model_len":128000}]}"#,
    )?;
    document["fallback_chain"] = json!([{"provider":"custom", "model":"fixture-secondary"}]);

    for status in [
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::UNAUTHORIZED,
    ] {
        let primary = Endpoint::bind(&runtime, status)?;
        let secondary = Endpoint::bind(&runtime, StatusCode::OK)?;
        document["provider"]["endpoint"] = json!(primary.base);
        document["provider"]["accounts"] = json!([{
            "id": "custom",
            "route": "secondary-chat",
            "account": "fixture-secondary-account",
            "credential_version": "fixture-secondary-v1",
            "policy_version": "fixture-policy-v1",
            "protocol_family": "openai-compatible",
            "credential": "secondary.credential",
            "discovery": "secondary-models.json",
            "endpoint": secondary.base
        }]);
        std::fs::write(&config, serde_json::to_vec(&document)?)?;
        let mut command = scratch.command(APP.as_ref());
        command.env_remove("GRAPT_SERVICE_TIER").args([
            "run",
            "--embedded",
            "--ephemeral",
            "--service",
            text(&profile)?,
            "--product",
            APP,
            "hello",
        ]);
        let (exit, stdout, stderr) = scratch.finish(command)?;
        let primary_requests: Vec<_> = primary.requests.try_iter().collect();
        if status == StatusCode::TOO_MANY_REQUESTS {
            assert!(
                (2..=4).contains(&primary_requests.len()),
                "{stdout}{stderr}"
            );
        } else {
            assert_eq!(primary_requests.len(), 1, "{status}: {stdout}{stderr}");
        }
        for request in primary_requests {
            assert_eq!(request.path, "/v1/responses");
            assert_eq!(request.json["model"], "gpt-5.6");
            assert_eq!(
                request.authorization.as_deref(),
                Some("Bearer provider-placeholder")
            );
        }
        if status == StatusCode::UNAUTHORIZED {
            assert!(!exit.success(), "{stdout}{stderr}");
            assert!(
                secondary.requests.try_recv().is_err(),
                "401 sent a fallback request"
            );
        } else {
            assert!(exit.success(), "{status}: {stdout}{stderr}");
            assert!(stdout.contains("wire answer"), "{status}: {stdout}{stderr}");
            let request = secondary.requests.try_recv()?;
            assert_eq!(request.path, "/v1/chat/completions");
            assert_eq!(request.json["model"], "fixture-secondary");
            assert_eq!(
                request.authorization.as_deref(),
                Some("Bearer secondary-placeholder")
            );
            assert!(secondary.requests.try_recv().is_err());
            let trace = stderr
                .lines()
                .find_map(|line| {
                    let (_, json) = line.split_once("provider-fallback ")?;
                    serde_json::from_str::<Value>(json).ok()
                })
                .ok_or("no structured provider fallback trace")?;
            assert_eq!(trace["status"], status.as_u16());
            assert_eq!(trace["from"]["model"], "gpt-5.6");
            assert_eq!(trace["to"]["model"], "fixture-secondary");
        }
    }
    Ok(())
}
