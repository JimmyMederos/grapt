use super::super::*;
use crate::runtime::tests::fixtures::{http_request as request, http_response as response};
use crate::McpProtocolError;
use serde_json::json;
use std::error::Error;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

type FixtureError = Box<dyn Error + Send + Sync>;
type FixtureTask = tokio::task::JoinHandle<Result<Vec<String>, FixtureError>>;
type TestResult = Result<(), Box<dyn Error>>;
const BUDGET: Duration = Duration::from_secs(5);

async fn fixture(
    disconnect_call: bool,
    refuse_first: bool,
) -> Result<(String, FixtureTask), Box<dyn Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        if refuse_first {
            let (mut stream, _) = listener.accept().await?;
            assert!(request(&mut stream).await?.contains("\"initialize\""));
            stream
                .write_all(response("503 Service Unavailable", "", "").as_bytes())
                .await?;
        }
        let expected = if disconnect_call { 5 } else { 4 };
        let mut step = 0;
        let mut lifecycle_get = false;
        for _ in 0..expected + 1 {
            let (mut stream, _) = listener.accept().await?;
            let request = request(&mut stream).await?;
            let lower = request.to_ascii_lowercase();
            if request.starts_with("GET ") && !lower.contains("last-event-id:") {
                assert!(!lifecycle_get, "duplicate lifecycle subscription");
                assert!(lower.contains("mcp-session-id: remote-fixture"));
                lifecycle_get = true;
                stream
                    .write_all(response("405 Method Not Allowed", "", "").as_bytes())
                    .await?;
                requests.push(request);
                if step == expected {
                    break;
                }
                continue;
            }
            let (_, body) = request
                .split_once("\r\n\r\n")
                .ok_or("fixture request lacks headers")?;
            let message: Value = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_str(body)?
            };
            let reply = reply(step, &message, &request, disconnect_call);
            stream.write_all(reply.as_bytes()).await?;
            requests.push(request);
            step += 1;
            if step == expected && lifecycle_get {
                break;
            }
        }
        assert_eq!(step, expected, "protocol exchange did not complete");
        assert!(
            lifecycle_get,
            "initialized session did not open its notification reader"
        );
        Ok(requests)
    });
    Ok((url, task))
}

/// The fixture server's scripted reply to the `step`th protocol message,
/// asserting that the client sent the message that step expects.
fn reply(step: usize, message: &Value, request: &str, disconnect_call: bool) -> String {
    let id = message["id"].clone();
    match step {
        0 => {
            assert_eq!(message["method"], "initialize");
            response(
                "200 OK",
                "Content-Type: application/json\r\nMcp-Session-Id: remote-fixture\r\n",
                &json!({
                    "jsonrpc":"2.0", "id":id, "result": {
                        "protocolVersion":"2025-06-18", "serverInfo":{"name":"remote-fixture"},
                        "capabilities":{"tools":{}}
                    }
                })
                .to_string(),
            )
        }
        1 => {
            assert_eq!(message["method"], "notifications/initialized");
            response("202 Accepted", "", "")
        }
        2 => {
            assert_eq!(message["method"], "tools/list");
            response(
                "200 OK",
                "Content-Type: application/json\r\n",
                &json!({
                    "jsonrpc":"2.0", "id":id, "result":{"tools":[{
                        "name":"echo", "inputSchema":{"type":"object"}
                    }]}
                })
                .to_string(),
            )
        }
        3 => {
            assert_eq!(message["method"], "tools/call");
            if disconnect_call {
                response(
                    "200 OK",
                    "Content-Type: text/event-stream\r\n",
                    "id: primed\ndata:\n\nid: incomplete\ndata: {",
                )
            } else {
                response("200 OK", "Content-Type: application/json\r\n", &json!({
                    "jsonrpc":"2.0", "id":id, "result":{"content":[{"type":"text","text":"remote result"}]}
                }).to_string())
            }
        }
        _ => {
            assert!(
                request.starts_with("GET "),
                "a tool call was replayed instead of resumed"
            );
            assert!(request
                .to_ascii_lowercase()
                .contains("last-event-id: primed"));
            response("405 Method Not Allowed", "", "")
        }
    }
}

fn declaration(url: String) -> Declaration {
    Declaration::Remote {
        url,
        headers: BTreeMap::new(),
        oauth: false,
        timeouts: McpTimeouts {
            startup: BUDGET,
            catalog: BUDGET,
            execution: BUDGET,
        },
    }
}

async fn approval(registry: &McpRegistry, url: String) -> Result<LaunchIdentity, String> {
    registry
        .with_status(
            "/remote-fixture",
            &BTreeMap::from([("remote".to_owned(), declaration(url))]),
            |entries| match entries.get("remote") {
                Some(ServerEntry::Live(live)) => Ok(live.launch().clone()),
                Some(entry) => Err(format!("fixture did not connect: {}", entry.detail())),
                None => Err("fixture server missing".to_owned()),
            },
        )
        .await
}

#[tokio::test]
async fn registered_remote_server_discovers_and_executes_through_the_existing_session_owner(
) -> TestResult {
    let (url, server) = fixture(false, false).await?;
    let registry = registry(Arc::new(grapt_store::SystemClock))?;
    let approved = approval(&registry, url).await?;
    let tool = McpToolName::new("echo").ok_or("fixture tool name")?;
    let result = registry
        .call(
            crate::runtime::CallTarget {
                location: "/remote-fixture",
                server: "remote",
                tool: &tool,
                approved: &approved,
            },
            "call-once",
            json!({"text":"hello"}),
            BUDGET,
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
    assert!(result.text().contains("remote result"));
    let repeated = registry
        .call(
            crate::runtime::CallTarget {
                location: "/remote-fixture",
                server: "remote",
                tool: &tool,
                approved: &approved,
            },
            "call-once",
            json!({"text":"hello"}),
            BUDGET,
        )
        .await;
    assert!(matches!(repeated, Err(McpCallRefusal::Session(_))));
    let requests = tokio::time::timeout(BUDGET, server)
        .await??
        .map_err(|error| error as Box<dyn Error>)?;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.contains("\"tools/call\""))
            .count(),
        1
    );
    let discovery = requests
        .iter()
        .find(|request| request.contains("\"tools/list\""))
        .ok_or("tool discovery missing")?;
    assert!(discovery
        .to_ascii_lowercase()
        .contains("mcp-protocol-version: 2025-06-18"));
    Ok(())
}

#[tokio::test]
async fn a_failed_remote_notification_stream_retires_connected_status() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    let (fail, fail_get) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut get = None;
        let mut step = 0;
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().await?;
            let request = request(&mut stream).await?;
            if request.starts_with("GET ") {
                get = Some(stream);
            } else {
                let (_, body) = request.split_once("\r\n\r\n").ok_or("POST body")?;
                let message = serde_json::from_str(body)?;
                stream
                    .write_all(reply(step, &message, &request, false).as_bytes())
                    .await?;
                step += 1;
            }
        }
        fail_get.await?;
        get.ok_or("missing notification GET")?
            .write_all(response("400 Bad Request", "", "").as_bytes())
            .await?;
        Ok::<_, FixtureError>(())
    });
    let registry = registry(Arc::new(grapt_store::SystemClock))?;
    approval(&registry, url).await?;
    assert!(registry
        .server_unavailable("/remote-fixture", "remote")
        .await
        .is_none());
    fail.send(()).map_err(|_| "fixture GET ended early")?;
    tokio::time::timeout(BUDGET, server)
        .await??
        .map_err(|error| error as Box<dyn Error>)?;
    tokio::time::timeout(BUDGET, async {
        loop {
            if let Some((reason, _)) = registry
                .server_unavailable("/remote-fixture", "remote")
                .await
            {
                assert_eq!(
                    reason,
                    grapt_session::execution::StateEngineServerFailure::Disconnected
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn an_ambiguous_remote_call_is_never_replayed_or_lent_to_another_call() -> TestResult {
    let (url, server) = fixture(true, false).await?;
    let registry = registry(Arc::new(grapt_store::SystemClock))?;
    let approved = approval(&registry, url).await?;
    let tool = McpToolName::new("echo").ok_or("fixture tool name")?;
    let first = registry
        .call(
            crate::runtime::CallTarget {
                location: "/remote-fixture",
                server: "remote",
                tool: &tool,
                approved: &approved,
            },
            "ambiguous",
            json!({}),
            BUDGET,
        )
        .await;
    assert!(matches!(first, Err(McpCallRefusal::Disconnected(_))));
    let second = registry
        .call(
            crate::runtime::CallTarget {
                location: "/remote-fixture",
                server: "remote",
                tool: &tool,
                approved: &approved,
            },
            "ambiguous",
            json!({}),
            BUDGET,
        )
        .await;
    assert!(matches!(
        second,
        Err(McpCallRefusal::NotConnected(_)) | Err(McpCallRefusal::Session(_))
    ));
    let requests = tokio::time::timeout(BUDGET, server)
        .await??
        .map_err(|error| error as Box<dyn Error>)?;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.contains("\"tools/call\""))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn remote_declaration_debug_does_not_expose_query_credentials() {
    let declaration = declaration("https://example.com/mcp?token=private-query".to_owned());
    assert!(!format!("{declaration:?}").contains("private-query"));
}

#[tokio::test]
async fn resource_refusal_keeps_the_remote_protocol_cause() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    let peer = tokio::spawn(async move {
        let mut posts = 0;
        for _ in 0..5 {
            let (mut stream, _) = listener.accept().await?;
            let request = request(&mut stream).await?;
            let answer = if request.starts_with("GET ") {
                response("405 Method Not Allowed", "", "")
            } else {
                let (_, body) = request.split_once("\r\n\r\n").ok_or("missing POST body")?;
                let message: Value = serde_json::from_str(body)?;
                let answer = match posts {
                    0 => response(
                        "200 OK",
                        "Content-Type: application/json\r\nMcp-Session-Id: remote-fixture\r\n",
                        &json!({
                            "jsonrpc":"2.0", "id":message["id"], "result":{
                                "protocolVersion":"2025-06-18", "serverInfo":{"name":"remote-fixture"},
                                "capabilities":{"tools":{},"resources":{}}
                            }
                        }).to_string(),
                    ),
                    3 => {
                        assert_eq!(message["method"], "resources/read");
                        response(
                            "200 OK", "Content-Type: application/json\r\n",
                            &json!({"jsonrpc":"2.0", "id":message["id"],
                                "error":{"code":-32001,"message":"fixture resource refused"}}).to_string(),
                        )
                    }
                    _ => reply(posts, &message, &request, false),
                };
                posts += 1;
                answer
            };
            stream.write_all(answer.as_bytes()).await?;
        }
        assert_eq!(posts, 4);
        Ok::<_, FixtureError>(())
    });
    let registry = registry(Arc::new(grapt_store::SystemClock))?;
    let declared = BTreeMap::from([("remote".to_owned(), declaration(url))]);
    let (_, result) = registry
        .content_servers("/remote-fixture", "/remote-fixture", &declared)
        .await
        .into_iter()
        .next()
        .ok_or("server missing")?;
    let error = result?
        .resource("memo://fixture")
        .await
        .err()
        .ok_or("read accepted")?;
    let channel = error
        .source()
        .and_then(|cause| cause.downcast_ref::<Box<ChannelError>>())
        .ok_or("missing channel source")?;
    let source = channel
        .source()
        .and_then(|cause| cause.downcast_ref::<McpProtocolError>());
    assert!(matches!(
        source,
        Some(McpProtocolError::ServerError { code: -32001, .. })
    ));
    assert_eq!(error.to_string(), format!("remote: {channel}"));
    tokio::time::timeout(BUDGET, peer)
        .await??
        .map_err(|error| error as Box<dyn Error>)?;
    Ok(())
}

#[tokio::test]
async fn unavailable_remote_keeps_healthy_routes_and_recovers_once_on_refresh() -> TestResult {
    let (url, server) = fixture(false, true).await?;
    let registry = registry(Arc::new(grapt_store::SystemClock))?;
    let declared = BTreeMap::from([
        ("remote".into(), declaration(url)),
        (
            "sibling".into(),
            crate::runtime::tests::fixtures::healthy_local("sibling"),
        ),
    ]);
    let catalog = || {
        registry.with_tool_catalog_at("work", ".", &declared, false, None, |entries, pending| {
            assert!(pending.is_empty());
            tool_definitions(entries, &[])
        })
    };
    let initial = catalog().await;
    assert!(initial.routes.contains_key("sibling_stateengine_resume"));
    assert!(!initial.routes.contains_key("remote_echo"));
    assert_eq!(registry.connect_attempts(), 2);
    let recovered = catalog().await;
    assert!(recovered.routes.contains_key("sibling_stateengine_resume"));
    let route = recovered
        .routes
        .get("remote_echo")
        .ok_or("remote did not recover")?;
    assert_eq!(catalog().await.routes, recovered.routes);
    assert_eq!(registry.connect_attempts(), 3);
    let result = registry
        .call(
            CallTarget {
                location: "work",
                server: "remote",
                tool: &route.tool,
                approved: &route.launch,
            },
            "recovered",
            json!({}),
            BUDGET,
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
    assert!(result.text().contains("remote result"));
    tokio::time::timeout(BUDGET, server)
        .await??
        .map_err(|error| error as Box<dyn Error>)?;
    Ok(())
}

#[tokio::test]
async fn live_remote_protocol_failure_does_not_retry_after_retirement() -> TestResult {
    let (url, server) = fixture(false, false).await?;
    let registry = registry(Arc::new(grapt_store::SystemClock))?;
    approval(&registry, url.clone()).await?;
    let declared = BTreeMap::from([("remote".into(), declaration(url))]);
    registry
        .with_status("/remote-fixture", &declared, |entries| {
            let ServerEntry::Live(live) = &entries["remote"] else {
                panic!("expected a live remote");
            };
            live.io
                .observe_terminal(Unusable::Failed("invalid catalog".into()));
            live.io.retire();
        })
        .await;
    server.abort();
    registry
        .with_status("/remote-fixture", &declared, |entries| {
            assert!(matches!(&entries["remote"], ServerEntry::Live(live)
            if matches!(live.observed_unusable(), Some(Unusable::Failed(_)))));
        })
        .await;
    assert_eq!(registry.connect_attempts(), 1);
    Ok(())
}
