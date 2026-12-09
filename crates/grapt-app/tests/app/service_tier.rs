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

#[test]
fn sends_service_tier_over_responses_and_chat_and_omits_it_by_default() -> TestResult {
    let scratch = Scratch::new()?;
    let profile = provider_profile(&scratch.0.join("provider"))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (seen, requests) = std::sync::mpsc::sync_channel::<(String, Value)>(8);
    let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let address = listener.local_addr()?;
    runtime.spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let seen = seen.clone();
            let service = service_fn(move |request: Request<Incoming>| {
                let seen = seen.clone();
                async move {
                    let (head, body) = request.into_parts();
                    let path = head.uri.path().to_owned();
                    let payload = body.collect().await.map(|body| body.to_bytes()).ok();
                    if let Some(json) = payload
                        .as_ref()
                        .and_then(|bytes| serde_json::from_slice(bytes).ok())
                    {
                        let _ = seen.try_send((path.clone(), json));
                    }
                    let body = if path.ends_with("/chat/completions") {
                        CHAT
                    } else {
                        RESPONSES
                    };
                    let mut response =
                        Response::new(Full::new(Bytes::from_static(body.as_bytes())));
                    response.headers_mut().insert(
                        hyper::header::CONTENT_TYPE,
                        hyper::header::HeaderValue::from_static("text/event-stream"),
                    );
                    Ok::<_, Infallible>(response)
                }
            });
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(socket), service)
                    .await;
            });
        }
    });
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
            document["provider"]["endpoint"] = json!(format!("http://{address}/v1"));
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
            let (observed_path, request) = requests.try_recv()?;
            assert_eq!(observed_path, path);
            assert_eq!(
                request.get("service_tier"),
                expected.map(Value::from).as_ref()
            );
        }
    }
    Ok(())
}
