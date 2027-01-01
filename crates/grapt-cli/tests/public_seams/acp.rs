use super::support::MINTED;
use super::*;
use grapt_cli::bounds::MAX_ACP_INFLIGHT;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

#[path = "../../../../test-support/executable.rs"]
mod executable;

async fn binary_acp(
    root: &Scratch,
    mut scripts: Vec<Script>,
) -> TestResult<(
    tokio::process::Child,
    tokio::task::JoinHandle<TestResult<Vec<String>>>,
)> {
    static PREPARED: std::sync::OnceLock<Result<u64, String>> = std::sync::OnceLock::new();
    PREPARED
        .get_or_init(|| executable::prepare(Path::new(env!("CARGO_BIN_EXE_grapt-cli"))))
        .as_ref()
        .map_err(|error| format!("ACP {error}"))?;
    let pid = std::process::id();
    let build = "grapt-cli-public-test";
    let health = format!(
        "{{\"schema\":\"secode.api.health.v1\",\"pid\":{pid},\"build\":\"{build}\",\"environment\":\"test\",\"service_instance\":\"instance-live\"}}"
    );
    scripts.push(Script::json("GET", "/api/health", 200, &health));
    let (endpoint, server) = spawn_server(scripts).await?;
    write_discovery_fixture(root.path(), pid, &endpoint, build)?;
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_grapt-cli"))
        .arg("acp")
        .arg("--service")
        .arg(root.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    Ok((child, server))
}

#[tokio::test]
async fn binary_acp_returns_initialize_while_stdin_remains_open() -> TestResult {
    let root = Scratch::new("acp-live-initialize")?;
    let (mut child, server) = binary_acp(&root, vec![]).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let stdout = child.stdout.take().ok_or("binary stdout pipe absent")?;
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1,\"clientCapabilities\":{},\"clientInfo\":{\"name\":\"test\",\"version\":\"1.0.0\"}}}\n")
        .await?;
    let mut reader = BufReader::new(stdout);
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        read_rpc_response(&mut reader, 1),
    )
    .await
    .map_err(|error| {
        format!(
            "ACP initialize response exceeded 5s: {error}; health fixture finished={}; child status={:?}",
            server.is_finished(),
            child.try_wait()
        )
    })??;
    assert_eq!(response["result"]["protocolVersion"], 1);
    assert!(
        child.try_wait()?.is_none(),
        "ACP exited while stdin remained open"
    );
    drop(stdin);
    assert!(child.wait().await?.success());
    assert_eq!(server.await??, ["GET /api/health"]);
    Ok(())
}

#[tokio::test]
async fn binary_acp_accepts_a_traced_client_envelope() -> TestResult {
    let root = Scratch::new("acp-traced-initialize")?;
    let (mut child, server) = binary_acp(&root, vec![]).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        // A request whose envelope contradicts itself is still refused.
        write_rpc(&mut stdin, serde_json::json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize", "result":{},
            "params":{"protocolVersion":1,"clientCapabilities":{}}
        })).await?;
        let refused = read_rpc_response(&mut stdout, 1).await?;
        assert_eq!(refused["error"]["code"], -32600, "{refused}");

        // Version 0 is below what Grapt speaks and is refused before init binds.
        write_rpc(&mut stdin, serde_json::json!({
            "jsonrpc":"2.0", "id":10, "method":"initialize",
            "params":{"protocolVersion":0,"clientCapabilities":{}}
        })).await?;
        let too_old = read_rpc_response(&mut stdout, 10).await?;
        assert_eq!(too_old["error"]["code"], -32602, "{too_old}");

        // A traced JSON-RPC client proposing a newer ACP version negotiates down
        // to the version Grapt speaks, with trace context beside the envelope
        // and `_meta` inside its parameters.
        write_rpc(&mut stdin, serde_json::json!({
            "jsonrpc":"2.0", "id":2, "method":"initialize",
            "params":{
                "protocolVersion":2,
                "clientCapabilities":{"fs":{"readTextFile":true,"writeTextFile":true},"terminal":true,"_meta":{}},
                "clientInfo":{"name":"traced-client","version":"0.0.1"},
                "_meta":{"client":"test"}
            },
            "traceId":"4bf92f3577b34da6a3ce929d0e0e4736",
            "spanId":"00f067aa0ba902b7",
            "sampled":true
        })).await?;
        let initialized = read_rpc_response(&mut stdout, 2).await?;
        assert_eq!(initialized["result"]["protocolVersion"], 1, "{initialized}");
        assert_eq!(initialized["result"]["authMethods"], serde_json::json!([]));

        // Later traced requests are read too; none is an auth method.
        write_rpc(&mut stdin, serde_json::json!({
            "jsonrpc":"2.0", "id":3, "method":"authenticate",
            "params":{"methodId":"any","_meta":{}}, "traceId":"t", "spanId":"s", "sampled":false
        })).await?;
        let refused = read_rpc_response(&mut stdout, 3).await?;
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
        assert_eq!(refused["error"]["data"]["methodId"], "any");
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    }).await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    assert_eq!(server.await??, ["GET /api/health"]);
    Ok(())
}

#[tokio::test]
async fn binary_acp_refuses_an_id_that_cannot_fit_a_response_and_keeps_serving() -> TestResult {
    let root = Scratch::new("acp-oversized-id")?;
    let (mut child, server) = binary_acp(&root, vec![]).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    let mut request = serde_json::json!({
        "jsonrpc":"2.0", "id":"", "method":"initialize", "params":{"protocolVersion":1,"clientCapabilities":{}}
    });
    let bytes = CliLimits::production().values().stdin_record_bytes;
    request["id"] = "x".repeat(bytes - request.to_string().len()).into();
    assert_eq!(request.to_string().len(), 262_144);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        write_rpc(&mut stdin, request).await?;
        let mut line = String::new();
        assert_ne!(stdout.read_line(&mut line).await?, 0, "ACP closed on the oversized ID");
        let refused: serde_json::Value = serde_json::from_str(&line)?;
        assert_eq!(refused["id"], serde_json::Value::Null);
        assert_eq!(refused["error"]["code"], -32600);
        assert_eq!(refused["error"]["message"], "ACP request id exceeds the response frame bound");

        write_rpc(&mut stdin, serde_json::json!({
            "jsonrpc":"2.0", "id":3, "method":"initialize", "params":{"protocolVersion":1,"clientCapabilities":{}}
        })).await?;
        let response = read_rpc_response(&mut stdout, 3).await?;
        assert_eq!(response["result"]["protocolVersion"], 1, "{response}");
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    }).await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    assert_eq!(server.await??, ["GET /api/health"]);
    Ok(())
}

#[tokio::test]
async fn acp_broken_stdout_terminates_an_inflight_connection() -> TestResult {
    let (agent_input, mut client_input) = tokio::io::duplex(4_096);
    let (agent_output, client_output) = tokio::io::duplex(4_096);
    drop(client_output);
    let task = tokio::spawn(serve_acp(
        client("http://127.0.0.1:9")?,
        agent_input,
        agent_output,
        tokio::io::sink(),
        CliLimits::production(),
    ));
    write_rpc(&mut client_input, serde_json::json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"fixture","version":"1"}}
    })).await?;
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), task).await??;
    assert!(
        matches!(
            outcome,
            Err(AcpConnectionError::Write(_) | AcpConnectionError::OutputClosed)
        ),
        "broken ACP stdout did not terminate the connection: {outcome:?}"
    );
    drop(client_input);
    Ok(())
}

#[tokio::test]
async fn acp_session_registration_is_live_and_deduplicated_per_session_config() -> TestResult {
    let (cwd, encoded_cwd) = if cfg!(windows) {
        ("C:/workspace", "C%3A%2Fworkspace")
    } else {
        ("/workspace", "%2Fworkspace")
    };
    let scripts = mcp_registration_script(cwd, encoded_cwd);
    let (endpoint, server) = spawn_server(scripts).await?;
    let (agent_input, mut client_input) = tokio::io::duplex(65_536);
    let (agent_output, client_output) = tokio::io::duplex(65_536);
    let task = tokio::spawn(serve_acp(
        client(&endpoint)?,
        agent_input,
        agent_output,
        tokio::io::sink(),
        CliLimits::production(),
    ));
    let mut output = BufReader::new(client_output);
    write_rpc(&mut client_input, serde_json::json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"fixture","version":"1"}}
    })).await?;
    let initialized = read_rpc_response(&mut output, 1).await?;
    assert_eq!(
        initialized["result"]["agentCapabilities"]["mcpCapabilities"],
        serde_json::json!({
            "http": true, "sse": false,
            "_meta": {"grapt/mcpServers": {"scope": "session", "normalizedCwd": true}}
        })
    );
    assert_eq!(
        initialized["result"]["agentCapabilities"]["_meta"],
        serde_json::json!({
            "grapt/backgroundEvents": {"version": 1, "notifications":
                ["_grapt/background_turn_ended", "_grapt/background_work_ended"]},
            "grapt/api": super::acp_door::advertised()
        })
    );

    let local = serde_json::json!({"name":"tools","command":"runner","args":["serve"],"env":[{"name":"TOKEN","value":"private"}]});
    let remote = serde_json::json!({"type":"http","name":"docs/api","url":"https://example.com/mcp","headers":[{"name":"Authorization","value":"Bearer private"}]});
    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":2, "method":"session/new",
        "params":{"cwd":cwd,"mcpServers":[local.clone(),remote.clone()]}
        }),
    )
    .await?;
    let created = read_rpc_response(&mut output, 2).await?;
    assert_eq!(created["result"]["sessionId"], "ses_1", "{created}");
    assert_eq!(
        created["result"]["configOptions"][0]["currentValue"],
        "vendor/slash/model/name"
    );

    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":3, "method":"session/resume",
        "params":{"cwd":cwd,"sessionId":"ses_1","mcpServers":[local.clone(),remote]}
        }),
    )
    .await?;
    let resumed = read_rpc_response(&mut output, 3).await?;
    assert!(
        resumed.get("error").is_none(),
        "the same MCP servers were refused on resume: {resumed}"
    );

    set_session_config(&mut client_input, &mut output, cwd).await?;
    drop(client_input);
    task.await??;
    let requests = server.await??;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("PUT /api/mcp"))
            .count(),
        3,
        "each attach must name its whole set once"
    );
    Ok(())
}

async fn set_session_config(
    input: &mut tokio::io::DuplexStream,
    output: &mut BufReader<tokio::io::DuplexStream>,
    cwd: &str,
) -> TestResult {
    write_rpc(input, serde_json::json!({
        "jsonrpc":"2.0", "id":4, "method":"session/resume",
        "params":{"cwd":cwd,"sessionId":"ses_1","mcpServers":[{"name":"tools","command":"runner","args":["changed"],"env":[]}]}
    })).await?;
    let changed = read_rpc_response(output, 4).await?;
    assert!(
        changed.get("error").is_none(),
        "changed MCP registration did not reconcile: {changed}"
    );
    write_rpc(
        input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":5, "method":"session/set_config_option",
            "params":{"sessionId":"ses_1","configId":"effort","value":"low"}
        }),
    )
    .await?;
    let effort = read_rpc_response(output, 5).await?;
    assert_eq!(
        effort["result"]["configOptions"][1]["currentValue"], "low",
        "{effort}"
    );
    write_rpc(
        input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":6, "method":"session/set_mode",
            "params":{"sessionId":"ses_1","modeId":"review"}
        }),
    )
    .await?;
    assert!(read_rpc_response(output, 6).await?.get("error").is_none());
    Ok(())
}

/// One attach's whole set: whatever it leaves out ends.
pub(super) fn replaced_mcp(session: &str, servers: serde_json::Value) -> Script {
    Script::status("PUT", format!("/api/mcp?session={session}"), 204)
        .expect_json(serde_json::json!({"servers":servers}))
}

fn mcp_registration_script(cwd: &str, encoded_cwd: &str) -> Vec<Script> {
    let tools = |argument: &str, environment: serde_json::Value| {
        serde_json::json!({"name":"tools","config":{"type":"local",
            "command":["runner",argument],"environment":environment}})
    };
    let docs = serde_json::json!({"name":"docs/api","config":{"type":"remote",
        "url":"https://example.com/mcp","headers":{"Authorization":"Bearer private"},"oauth":false}});
    let both = serde_json::json!([tools("serve", serde_json::json!({"TOKEN":"private"})), docs]);
    let query = format!("?location%5Bdirectory%5D={encoded_cwd}");
    let default = r#"{"data":{"providerID":"vendor/slash","id":"model/name","variant":"high"}}"#;
    let models = r#"{"data":[{"providerID":"vendor/slash","id":"model/name","name":"Model","enabled":true,"variants":[{"id":"high"},{"id":"low"}]}]}"#;
    let agents = r#"{"data":[{"id":"build","name":"Build","mode":"primary","hidden":false},{"id":"review","name":"Review","mode":"primary","hidden":false}]}"#;
    let empty = r#"{"data":[]}"#;
    let session = format!(
        r#"{{"data":{{"id":"ses_1","title":"ACP","location":{{"directory":"{cwd}"}},"agent":"build","model":{{"providerID":"vendor/slash","id":"model/name","variant":"high"}}}}}}"#
    );
    let mut scripts = Vec::new();
    for _ in 0..3 {
        scripts.extend([
            Script::json("GET", format!("/api/model/default{query}"), 200, default),
            Script::json("GET", format!("/api/model{query}"), 200, models),
            Script::json("GET", format!("/api/agent{query}"), 200, agents),
            Script::json("GET", format!("/api/command{query}"), 200, empty),
            Script::json("GET", format!("/api/skill{query}"), 200, empty),
        ]);
    }
    scripts.extend([
        Script::json("POST", "/api/session", 200, &session),
        Script::json("GET", "/api/session/ses_1", 200, &session),
        Script::json("GET", "/api/session/ses_1", 200, &session),
        replaced_mcp("ses_1", both.clone()),
        replaced_mcp("ses_1", both),
        replaced_mcp(
            "ses_1",
            serde_json::json!([tools("changed", serde_json::json!({}))]),
        ),
        Script::status("POST", "/api/session/ses_1/model", 204).expect_json(
            serde_json::json!({"model":{"providerID":"vendor/slash","id":"model/name","variant":"low"}}),
        ),
        Script::status("POST", "/api/session/ses_1/agent", 204)
            .expect_json(serde_json::json!({"agent":"review"})),
    ]);
    scripts
}

/// Benchmark rerun 2026-10-07: selecting a model chose its FIRST effort, so
/// every ACP session sent "low" where Codex sends the account default. No
/// effort is chosen until the client chooses one, and "default" clears it.
#[tokio::test]
async fn acp_leaves_an_unchosen_effort_to_the_account_default() -> TestResult {
    let (cwd, encoded_cwd) = if cfg!(windows) {
        ("C:/workspace", "C%3A%2Fworkspace")
    } else {
        ("/workspace", "%2Fworkspace")
    };
    let query = format!("?location%5Bdirectory%5D={encoded_cwd}");
    let default = r#"{"data":{"providerID":"vendor","id":"model"}}"#;
    let models = r#"{"data":[{"providerID":"vendor","id":"model","name":"Model","enabled":true,"variants":[{"id":"low"},{"id":"medium"},{"id":"high"}]}]}"#;
    let agents = r#"{"data":[{"id":"build","name":"Build","mode":"primary","hidden":false}]}"#;
    let empty = r#"{"data":[]}"#;
    let session = format!(
        r#"{{"data":{{"id":"ses_1","title":"ACP","location":{{"directory":"{cwd}"}},"agent":"build","model":{{"providerID":"vendor","id":"model"}}}}}}"#
    );
    let unchosen = serde_json::json!({"model":{"providerID":"vendor","id":"model"}});
    let scripts = vec![
        Script::json("GET", format!("/api/model/default{query}"), 200, default),
        Script::json("GET", format!("/api/model{query}"), 200, models),
        Script::json("GET", format!("/api/agent{query}"), 200, agents),
        Script::json("GET", format!("/api/command{query}"), 200, empty),
        Script::json("GET", format!("/api/skill{query}"), 200, empty),
        Script::json("POST", "/api/session", 200, &session),
        Script::status("POST", "/api/session/ses_1/model", 204).expect_json(unchosen.clone()),
        Script::status("POST", "/api/session/ses_1/model", 204).expect_json(
            serde_json::json!({"model":{"providerID":"vendor","id":"model","variant":"high"}}),
        ),
        Script::status("POST", "/api/session/ses_1/model", 204).expect_json(unchosen),
    ];
    let (endpoint, server) = spawn_server(scripts).await?;
    let (agent_input, mut client_input) = tokio::io::duplex(65_536);
    let (agent_output, client_output) = tokio::io::duplex(65_536);
    let task = tokio::spawn(serve_acp(
        client(&endpoint)?,
        agent_input,
        agent_output,
        tokio::io::sink(),
        CliLimits::production(),
    ));
    let mut output = BufReader::new(client_output);
    write_rpc(&mut client_input, serde_json::json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"fixture","version":"1"}}
    })).await?;
    read_rpc_response(&mut output, 1).await?;
    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":2, "method":"session/new",
            "params":{"cwd":cwd,"mcpServers":[]}
        }),
    )
    .await?;
    let created = read_rpc_response(&mut output, 2).await?;
    let effort = &created["result"]["configOptions"][1];
    assert_eq!(effort["id"], "effort", "{created}");
    assert_eq!(effort["currentValue"], "default", "{created}");
    assert_eq!(effort["options"][0]["value"], "default", "{created}");
    for (id, config, value, current) in [
        (3, "model", "vendor/model", "default"),
        (4, "effort", "high", "high"),
        (5, "effort", "default", "default"),
    ] {
        write_rpc(
            &mut client_input,
            serde_json::json!({
                "jsonrpc":"2.0", "id":id, "method":"session/set_config_option",
                "params":{"sessionId":"ses_1","configId":config,"value":value}
            }),
        )
        .await?;
        let changed = read_rpc_response(&mut output, id).await?;
        assert_eq!(
            changed["result"]["configOptions"][1]["currentValue"], current,
            "{config}={value}: {changed}"
        );
    }
    drop(client_input);
    task.await??;
    server.await??;
    Ok(())
}

#[tokio::test]
async fn acp_lifecycle_uses_durable_load_replay_resume_fork_close_delete_and_list() -> TestResult {
    let (cwd, encoded_cwd) = if cfg!(windows) {
        ("C:/workspace", "C%3A%2Fworkspace")
    } else {
        ("/workspace", "%2Fworkspace")
    };
    let scripts = lifecycle_script(cwd, encoded_cwd);
    let (endpoint, server) = spawn_server(scripts).await?;
    let (agent_input, mut client_input) = tokio::io::duplex(65_536);
    let (agent_output, client_output) = tokio::io::duplex(65_536);
    let task = tokio::spawn(serve_acp(
        client(&endpoint)?,
        agent_input,
        agent_output,
        tokio::io::sink(),
        CliLimits::production(),
    ));
    let mut output = BufReader::new(client_output);
    write_rpc(&mut client_input, serde_json::json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"fixture","version":"1"}}
    })).await?;
    assert!(read_rpc_response(&mut output, 1)
        .await?
        .get("error")
        .is_none());

    verify_parent_reconnection(&mut client_input, &mut output, cwd).await?;

    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":5, "method":"session/fork",
            "params":{"cwd":cwd,"sessionId":"ses_parent"}
        }),
    )
    .await?;
    let forked = read_rpc_response(&mut output, 5).await?;
    assert_eq!(forked["result"]["sessionId"], "ses_child", "{forked}");

    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":6, "method":"session/delete",
            "params":{"sessionId":"ses_child"}
        }),
    )
    .await?;
    assert!(read_rpc_response(&mut output, 6)
        .await?
        .get("error")
        .is_none());

    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":7, "method":"session/list",
            "params":{"cwd":cwd,"cursor":"cursor_1"}
        }),
    )
    .await?;
    let listed = read_rpc_response(&mut output, 7).await?;
    assert_eq!(
        listed["result"]["sessions"][0]["sessionId"], "ses_parent",
        "{listed}"
    );
    assert_eq!(listed["result"]["sessions"][0]["cwd"], cwd);
    assert_eq!(listed["result"]["nextCursor"], "cursor_2");

    drop(client_input);
    task.await??;
    let requests = server.await??;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.contains("/message?order=asc&limit=200"))
            .count(),
        2,
        "load and fork must replay, while resume must not"
    );
    Ok(())
}

async fn verify_parent_reconnection(
    input: &mut tokio::io::DuplexStream,
    output: &mut BufReader<tokio::io::DuplexStream>,
    cwd: &str,
) -> TestResult {
    write_rpc(
        input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":2, "method":"session/load",
            "params":{"cwd":cwd,"sessionId":"ses_parent","mcpServers":[]}
        }),
    )
    .await?;
    let (loaded, load_frames) = read_rpc_response_with_frames(output, 2).await?;
    assert!(loaded.get("error").is_none(), "{loaded}");
    let replayed = serde_json::to_string(&load_frames)?;
    assert!(replayed.contains("available_commands_update"));
    assert!(replayed.contains("review") && replayed.contains("audit"));
    assert!(replayed.contains("thought") && replayed.contains("answer"));

    write_rpc(
        input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":3, "method":"session/close",
            "params":{"sessionId":"ses_parent"}
        }),
    )
    .await?;
    assert!(read_rpc_response(output, 3).await?.get("error").is_none());

    write_rpc(
        input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":4, "method":"session/resume",
            "params":{"cwd":cwd,"sessionId":"ses_parent"}
        }),
    )
    .await?;
    assert!(read_rpc_response(output, 4).await?.get("error").is_none());

    Ok(())
}

fn lifecycle_script(cwd: &str, encoded_cwd: &str) -> Vec<Script> {
    let query = format!("?location%5Bdirectory%5D={encoded_cwd}");
    let default = r#"{"data":{"providerID":"vendor","id":"model","variant":"high"}}"#;
    let models = r#"{"data":[{"providerID":"vendor","id":"model","name":"Model","enabled":true,"variants":[{"id":"high"}]}]}"#;
    let agents = r#"{"data":[{"id":"build","name":"Build","mode":"primary","hidden":false}]}"#;
    let commands = r#"{"data":[{"name":"review","description":"Review code"}]}"#;
    let skills = r#"{"data":[{"name":"audit","description":"Audit changes","slash":true}]}"#;
    let parent = format!(
        r#"{{"data":{{"id":"ses_parent","title":"Parent","location":{{"directory":"{cwd}"}},"agent":"build","model":{{"providerID":"vendor","id":"model","variant":"high"}}}}}}"#
    );
    // The fork response is decoded as the typed Session.Info (ApiClient::fork_session).
    let child = format!(
        r#"{{"data":{{"id":"ses_child","parentID":"ses_parent","projectID":"prj_acp","cost":0.0,"tokens":{{"input":0.0,"output":0.0,"reasoning":0.0,"cache":{{"read":0.0,"write":0.0}}}},"time":{{"created":1.0,"updated":1.0}},"title":"Child","location":{{"directory":"{cwd}"}},"agent":"build","model":{{"providerID":"vendor","id":"model","variant":"high"}}}}}}"#
    );
    let history = r#"{"data":[{"id":"msg_user","type":"user","text":"hello"},{"id":"msg_agent","type":"assistant","content":[{"type":"reasoning","text":"thought"},{"type":"text","text":"answer"}]}]}"#;
    let mut scripts = Vec::new();
    for _ in 0..3 {
        scripts.extend([
            Script::json("GET", format!("/api/model/default{query}"), 200, default),
            Script::json("GET", format!("/api/model{query}"), 200, models),
            Script::json("GET", format!("/api/agent{query}"), 200, agents),
            Script::json("GET", format!("/api/command{query}"), 200, commands),
            Script::json("GET", format!("/api/skill{query}"), 200, skills),
        ]);
    }
    scripts.extend([
        Script::json("GET", "/api/session/ses_parent", 200, &parent),
        Script::json(
            "GET",
            "/api/session/ses_parent/message?order=asc&limit=200",
            200,
            history,
        ),
        replaced_mcp("ses_parent", serde_json::json!([])),
        Script::json("GET", "/api/session/ses_parent", 200, &parent),
        replaced_mcp("ses_parent", serde_json::json!([])),
        Script::json("GET", "/api/session/ses_parent", 200, &parent),
        Script::json("POST", "/api/session/ses_parent/fork", 200, &child)
            .expect_json(serde_json::json!({})),
        Script::json(
            "GET",
            "/api/session/ses_child/message?order=asc&limit=200",
            200,
            history,
        ),
        Script::status("DELETE", "/api/session/ses_child", 204),
        Script::json(
            "GET",
            format!("/api/session?order=desc&limit=100&directory={encoded_cwd}&cursor=cursor_1"),
            200,
            &format!(r#"{{"data":[{{"id":"ses_parent","title":"Parent","location":{{"directory":"{cwd}"}}}}],"cursor":{{"next":"cursor_2"}}}}"#),
        ),
    ]);
    scripts
}

#[tokio::test]
async fn acp_new_session_retries_a_transiently_incomplete_catalog() -> TestResult {
    let (cwd, endpoint_cwd) = if cfg!(windows) {
        ("C:/catalog-retry", "C:/catalog-retry")
    } else {
        ("/catalog-retry", "/catalog-retry")
    };
    let (endpoint, stop, server) = spawn_retrying_catalog_server(endpoint_cwd).await?;
    let (agent_input, mut client_input) = tokio::io::duplex(65_536);
    let (agent_output, client_output) = tokio::io::duplex(65_536);
    let task = tokio::spawn(serve_acp(
        client(&endpoint)?,
        agent_input,
        agent_output,
        tokio::io::sink(),
        CliLimits::production(),
    ));
    let mut output = BufReader::new(client_output);
    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize",
            "params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"fixture","version":"1"}}
        }),
    )
    .await?;
    assert!(read_rpc_response(&mut output, 1)
        .await?
        .get("error")
        .is_none());
    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":2, "method":"session/new",
            "params":{"cwd":cwd,"mcpServers":[]}
        }),
    )
    .await?;
    let created = read_rpc_response(&mut output, 2).await?;
    assert!(
        created["result"]["sessionId"] == "ses_retry",
        "catalog readiness was not retried to a successful session: {created}"
    );
    drop(client_input);
    task.await??;
    let _stopped = stop.send(());
    let requests = server.await??;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("GET /api/model/default?"))
            .count(),
        2,
        "catalog readiness was not retried exactly once after composition"
    );
    Ok(())
}

type DuplexRun = (serde_json::Value, Vec<serde_json::Value>, bool, Vec<String>);

/// One permission/form/file-sync prompt over loopback HTTP; `first` is the
/// content of the first edited file the turn synchronizes.
async fn duplex_run(label: &str, first_contents: &str, answer: bool) -> TestResult<DuplexRun> {
    let root = Scratch::new(label)?;
    let cwd = root.path().to_string_lossy().replace('\\', "/");
    let first = root.path().join("first.txt");
    let second = root.path().join("second.txt");
    std::fs::write(&first, first_contents)?;
    std::fs::write(&second, "second contents")?;
    let scripts = duplex_script(&cwd, &first, &second, answer);
    let (endpoint, server) = spawn_server(scripts).await?;
    let (agent_input, mut client_input) = tokio::io::duplex(65_536);
    let (agent_output, client_output) = tokio::io::duplex(65_536);
    let task = tokio::spawn(serve_acp(
        client(&endpoint)?,
        agent_input,
        agent_output,
        tokio::io::sink(),
        CliLimits::production(),
    ));
    let mut output = BufReader::new(client_output);
    write_rpc(&mut client_input, serde_json::json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{"protocolVersion":1,"clientCapabilities":{"fs":{"writeTextFile":true}},"clientInfo":{"name":"fixture","version":"1"}}
    })).await?;
    assert!(read_rpc_response(&mut output, 1)
        .await?
        .get("error")
        .is_none());
    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":2, "method":"session/new",
            "params":{"cwd":cwd,"mcpServers":[]}
        }),
    )
    .await?;
    let created = read_rpc_response(&mut output, 2).await?;
    assert_eq!(created["result"]["sessionId"], "ses_1", "{created}");
    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":3, "method":"session/prompt",
            "params":{"sessionId":"ses_1","prompt":[
                {"type":"text","text":"hello"},
                {"type":"resource_link","uri":"file:///work/input.txt","name":"input.txt"},
                {"type":"image","mimeType":"image/png","data":"AA==","uri":"file:///pixel.png"}
            ]}
        }),
    )
    .await?;

    let (terminal, frames, duplicate_seen) =
        observe_duplex_prompt(&mut client_input, &mut output, answer).await?;
    drop(client_input);
    task.await??;
    let requests = tokio::time::timeout(Duration::from_secs(10), server).await???;
    Ok((terminal, frames, duplicate_seen, requests))
}

#[tokio::test]
async fn acp_prompt_projects_duplex_events_permissions_files_usage_and_terminal_reason(
) -> TestResult {
    let (terminal, frames, duplicate_seen, requests) =
        duplex_run("acp-prompt-duplex", "first contents", true).await?;
    assert_duplex_prompt(&terminal, &frames, duplicate_seen)?;
    assert!(requests.contains(&"POST /api/session/ses_1/permission/per_1/reply".to_owned()));
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.as_str() == "POST /api/session/ses_1/interrupt")
            .count(),
        1,
        "the cancel must stop the turn's own run once; closing after it stops nothing"
    );
    assert!(requests.contains(&"POST /api/session/ses_1/form/frm_1/cancel".to_owned()));
    Ok(())
}

/// A client that ignores the permission request it was told to abandon
/// cannot hold a cancelled turn open for the 30-minute reply allowance.
#[tokio::test]
async fn acp_cancel_ends_a_turn_whose_client_never_answers_its_permission() -> TestResult {
    let (terminal, _, _, requests) = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        duplex_run("acp-prompt-unanswered", "first contents", false),
    )
    .await
    .map_err(|_| "a cancelled turn waited on an unanswered permission request")??;
    assert_eq!(terminal["result"]["stopReason"], "max_tokens", "{terminal}");
    assert!(!requests
        .iter()
        .any(|request| request.contains("/permission/per_1/reply")));
    Ok(())
}

async fn initialize_prompt_session(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut BufReader<tokio::process::ChildStdout>,
    cwd: &str,
) -> TestResult {
    write_rpc(stdin, serde_json::json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"protocolVersion":1,"clientCapabilities":{}}
    })).await?;
    assert_eq!(
        read_rpc_response(stdout, 1).await?["result"]["protocolVersion"],
        1
    );
    write_rpc(
        stdin,
        serde_json::json!({
            "jsonrpc":"2.0", "id":2, "method":"session/new", "params":{"cwd":cwd,"mcpServers":[]}
        }),
    )
    .await?;
    let session = read_rpc_response(stdout, 2).await?;
    assert_eq!(session["result"]["sessionId"], "ses_1", "{session}");
    Ok(())
}

async fn close_prompt_session(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut BufReader<tokio::process::ChildStdout>,
) -> TestResult {
    write_rpc(
        stdin,
        serde_json::json!({
            "jsonrpc":"2.0", "id":5, "method":"session/close", "params":{"sessionId":"ses_1"}
        }),
    )
    .await?;
    assert_eq!(
        read_rpc_response(stdout, 5).await?["result"],
        serde_json::json!({})
    );
    Ok(())
}

/// The fixture's last script: the client's own list after it closes, so a
/// close that sends nothing still lets the fixture end.
fn list_script() -> Script {
    Script::json(
        "GET",
        "/api/session?order=desc&limit=100",
        200,
        r#"{"data":[]}"#,
    )
}

async fn list_sessions(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut BufReader<tokio::process::ChildStdout>,
) -> TestResult {
    write_rpc(
        stdin,
        serde_json::json!({"jsonrpc":"2.0", "id":98, "method":"session/list", "params":{}}),
    )
    .await?;
    let listed = read_rpc_response(stdout, 98).await?;
    assert_eq!(
        listed["result"]["sessions"],
        serde_json::json!([]),
        "{listed}"
    );
    Ok(())
}

const ACP_CONNECTED: &str =
    "event: message\r\ndata: {\"type\":\"server.connected\",\"id\":\"evt_connected\",\"data\":{}}\r\n\r\n";
const CANCEL_FIRST: &str =
    r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"ses_1"}}"#;

fn prompt_frame(id: i64, session: &str, text: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc":"2.0", "id":id, "method":"session/prompt",
        "params":{"sessionId":session,"prompt":[{"type":"text","text":text}]}
    })
}

#[tokio::test]
async fn binary_acp_cancel_in_same_write_withholds_every_prompt() -> TestResult {
    let root = Scratch::new("acp-cancel-same-write")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    // Keep the listener open until the closing list. Any prompt POST or
    // interrupt reaching it is unscripted: nothing was admitted to stop.
    let scripts = new_session_scripts(&cwd, "ses_1")
        .into_iter()
        .chain([list_script()])
        .collect();
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        initialize_prompt_session(&mut stdin, &mut stdout, &cwd).await?;
        for id in 10..25 {
            let prompt = prompt_frame(id, "ses_1", "cancel this");
            stdin
                .write_all(format!("{prompt}\n{CANCEL_FIRST}\n\r\n").as_bytes())
                .await?;
            let response = read_rpc_response(&mut stdout, id).await?;
            assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
        }
        close_prompt_session(&mut stdin, &mut stdout).await?;
        list_sessions(&mut stdin, &mut stdout).await
    })
    .await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    assert!(!server
        .await??
        .iter()
        .any(|line| line == "POST /api/session/ses_1/prompt"));
    Ok(())
}

#[tokio::test]
async fn binary_acp_cancel_during_sse_handshake_withholds_the_prompt() -> TestResult {
    let root = Scratch::new("acp-cancel-handshake")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    let handshake_open = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let scripts = new_session_scripts(&cwd, "ses_1")
        .into_iter()
        .chain([
            Script::sse_chunks_open("/api/event", vec![])
                .require_header("x-grapt-approver: ses_1")
                .signal_response(Arc::clone(&handshake_open))
                .defer_sse(Arc::clone(&release), ACP_CONNECTED.into()),
            // Keep listening through the prompt response, so any prompt POST
            // or interrupt reaches the real listener and fails as unscripted.
            list_script(),
        ])
        .collect();
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        initialize_prompt_session(&mut stdin, &mut stdout, &cwd).await?;
        write_rpc(&mut stdin, prompt_frame(3, "ses_1", "cancel this")).await?;
        handshake_open.notified().await;
        stdin
            .write_all(format!("{CANCEL_FIRST}\n").as_bytes())
            .await?;
        // The reader dispatches the cancel before it answers a later request.
        write_rpc(
            &mut stdin,
            serde_json::json!({"jsonrpc":"2.0", "id":9, "method":"unknown"}),
        )
        .await?;
        assert_eq!(
            read_rpc_response(&mut stdout, 9).await?["error"]["code"],
            -32601
        );
        release.notify_one();
        let prompt = read_rpc_response(&mut stdout, 3).await?;
        assert_eq!(prompt["result"]["stopReason"], "cancelled", "{prompt}");
        close_prompt_session(&mut stdin, &mut stdout).await?;
        list_sessions(&mut stdin, &mut stdout).await
    })
    .await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    let requests = server.await??;
    assert_eq!(
        requests
            .iter()
            .filter(|line| *line == "POST /api/session/ses_1/interrupt")
            .count(),
        0,
        "a prompt that never submitted has no run to stop"
    );
    assert!(!requests
        .iter()
        .any(|line| line == "POST /api/session/ses_1/prompt"));
    Ok(())
}

#[tokio::test]
async fn binary_acp_same_write_cancel_leaves_other_sessions_unblocked() -> TestResult {
    let root = Scratch::new("acp-cancel-other-session")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    let first_posted = Arc::new(Notify::new());
    let interrupt_arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let scripts = new_session_scripts(&cwd, "ses_1")
        .into_iter()
        .chain(new_session_scripts(&cwd, "ses_2"))
        .chain([
            Script::sse_chunks_open("/api/event", vec![ACP_CONNECTED.into()])
                .require_header("x-grapt-approver: ses_1"),
            Script::json(
                "POST",
                "/api/session/ses_1/prompt",
                200,
                r#"{"data":{"id":"msg_inp_1"}}"#,
            )
            .signal_response(Arc::clone(&first_posted)),
            Script::status("POST", "/api/session/ses_1/interrupt", 204)
                .hold_response(Arc::clone(&interrupt_arrived), Arc::clone(&release)),
            Script::sse("GET", "/api/event", ACP_CONNECTED)
                .require_header("x-grapt-approver: ses_2"),
            Script::json("POST", "/api/session/ses_2/prompt", 200, QUEUED_PROMPT),
            no_pending("ses_1"),
            Script::json(
                "GET",
                "/api/session/ses_1/message?order=desc&limit=50",
                200,
                r#"{"data":[]}"#,
            ),
            list_script(),
        ])
        .collect();
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        initialize_prompt_session(&mut stdin, &mut stdout, &cwd).await?;
        write_rpc(&mut stdin, serde_json::json!({
            "jsonrpc":"2.0", "id":6, "method":"session/new", "params":{"cwd":cwd,"mcpServers":[]}
        })).await?;
        assert_eq!(
            read_rpc_response(&mut stdout, 6).await?["result"]["sessionId"],
            "ses_2"
        );
        write_rpc(&mut stdin, prompt_frame(3, "ses_1", "first")).await?;
        first_posted.notified().await;
        let second = prompt_frame(4, "ses_2", "second");
        stdin
            .write_all(format!("{second}\n{CANCEL_FIRST}\n").as_bytes())
            .await?;
        interrupt_arrived.notified().await;
        let response = read_rpc_response(&mut stdout, 4).await?;
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
        release.notify_one();
        let withdrawn = read_rpc_response(&mut stdout, 3).await?;
        assert_eq!(
            withdrawn["result"]["stopReason"], "cancelled",
            "{withdrawn}"
        );
        close_prompt_session(&mut stdin, &mut stdout).await?;
        list_sessions(&mut stdin, &mut stdout).await
    })
    .await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    server.await??;
    Ok(())
}

/// The service admits the prompt but its answer is lost, and a cancel waits
/// on that submission. The cancel withdraws the input by the id the client
/// chose before sending, so an admission nobody heard about never runs.
#[tokio::test]
async fn binary_acp_cancel_withdraws_a_prompt_whose_admission_answer_was_lost() -> TestResult {
    let root = Scratch::new("acp-cancel-lost-admission")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    let (posted, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let scripts = new_session_scripts(&cwd, "ses_1")
        .into_iter()
        .chain([
            Script::sse_chunks_open("/api/event", vec![ACP_CONNECTED.into()])
                .require_header("x-grapt-approver: ses_1"),
            Script::json("POST", "/api/session/ses_1/prompt", 200, "{}")
                .expect_json(serde_json::json!({"id":MINTED,"text":"lost","delivery":"steer"}))
                .hold_response(Arc::clone(&posted), Arc::clone(&release))
                .lose_response(),
            Script::status("POST", "/api/session/ses_1/interrupt", 204)
                .expect_json(serde_json::json!({"resumePending":true,"inputID":MINTED})),
            list_script(),
        ])
        .collect();
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        initialize_prompt_session(&mut stdin, &mut stdout, &cwd).await?;
        write_rpc(&mut stdin, prompt_frame(3, "ses_1", "lost")).await?;
        posted.notified().await;
        stdin
            .write_all(format!("{CANCEL_FIRST}\n").as_bytes())
            .await?;
        // The reader dispatches the cancel before it answers a later request.
        write_rpc(
            &mut stdin,
            serde_json::json!({"jsonrpc":"2.0", "id":9, "method":"unknown"}),
        )
        .await?;
        assert_eq!(
            read_rpc_response(&mut stdout, 9).await?["error"]["code"],
            -32601
        );
        release.notify_one();
        let prompt = read_rpc_response(&mut stdout, 3).await?;
        assert_eq!(prompt["result"]["stopReason"], "cancelled", "{prompt}");
        close_prompt_session(&mut stdin, &mut stdout).await?;
        list_sessions(&mut stdin, &mut stdout).await
    })
    .await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    // A stop the client never sent leaves its script waiting: fail, not hang.
    let requests = tokio::time::timeout(Duration::from_secs(10), server).await???;
    assert_eq!(
        requests
            .iter()
            .filter(|line| *line == "POST /api/session/ses_1/interrupt")
            .count(),
        1,
        "the lost admission is withdrawn once, by its own id: {requests:?}"
    );
    Ok(())
}

/// The service withdraws the queued input but the answer is lost. The stop
/// is asked again (a repeat changes nothing), the waiting turn settles as
/// cancelled against durable truth, and the next prompt is not held behind it.
#[tokio::test]
async fn binary_acp_lost_withdrawal_answer_settles_the_turn_and_frees_the_next() -> TestResult {
    let root = Scratch::new("acp-lost-withdrawal-answer")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    let posted = Arc::new(Notify::new());
    let stop = || {
        Script::status("POST", "/api/session/ses_1/interrupt", 204)
            .expect_json(serde_json::json!({"resumePending":true,"inputID":"msg_inp_q"}))
    };
    let scripts = new_session_scripts(&cwd, "ses_1")
        .into_iter()
        .chain([
            Script::sse_chunks_open("/api/event", vec![ACP_CONNECTED.into()])
                .require_header("x-grapt-approver: ses_1"),
            Script::json(
                "POST",
                "/api/session/ses_1/prompt",
                200,
                r#"{"data":{"id":"msg_inp_q"}}"#,
            )
            .signal_response(Arc::clone(&posted)),
            stop().lose_response(),
            stop(),
            no_pending("ses_1"),
            Script::json(
                "GET",
                "/api/session/ses_1/message?order=desc&limit=50",
                200,
                r#"{"data":[]}"#,
            ),
            Script::sse("GET", "/api/event", ACP_CONNECTED)
                .require_header("x-grapt-approver: ses_1"),
            Script::json("POST", "/api/session/ses_1/prompt", 200, QUEUED_PROMPT),
            list_script(),
        ])
        .collect();
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        initialize_prompt_session(&mut stdin, &mut stdout, &cwd).await?;
        write_rpc(&mut stdin, prompt_frame(3, "ses_1", "queued")).await?;
        posted.notified().await;
        stdin
            .write_all(format!("{CANCEL_FIRST}\n").as_bytes())
            .await?;
        let withdrawn = read_rpc_response(&mut stdout, 3).await?;
        assert_eq!(
            withdrawn["result"]["stopReason"], "cancelled",
            "{withdrawn}"
        );
        write_rpc(&mut stdin, prompt_frame(4, "ses_1", "next")).await?;
        let next = read_rpc_response(&mut stdout, 4).await?;
        assert_eq!(next["result"]["stopReason"], "end_turn", "{next}");
        close_prompt_session(&mut stdin, &mut stdout).await?;
        list_sessions(&mut stdin, &mut stdout).await
    })
    .await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    // A stop the client never sent leaves its script waiting: fail, not hang.
    let requests = tokio::time::timeout(Duration::from_secs(10), server).await???;
    assert_eq!(
        requests
            .iter()
            .filter(|line| *line == "POST /api/session/ses_1/interrupt")
            .count(),
        2,
        "a stop whose answer was lost is asked again: {requests:?}"
    );
    Ok(())
}

/// Every stop of a still-queued input goes unanswered. The input may still
/// run, so the turn must never be reported cancelled: it reports that the
/// cancel was not confirmed, and the close stops the input once more.
#[tokio::test]
async fn binary_acp_never_reports_cancelled_when_no_stop_of_a_queued_prompt_was_answered(
) -> TestResult {
    let root = Scratch::new("acp-unconfirmed-stop")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    let posted = Arc::new(Notify::new());
    let stop = || {
        Script::status("POST", "/api/session/ses_1/interrupt", 204)
            .expect_json(serde_json::json!({"resumePending":true,"inputID":"msg_inp_q"}))
    };
    let scripts = new_session_scripts(&cwd, "ses_1")
        .into_iter()
        .chain([
            Script::sse_chunks_open("/api/event", vec![ACP_CONNECTED.into()])
                .require_header("x-grapt-approver: ses_1"),
            Script::json(
                "POST",
                "/api/session/ses_1/prompt",
                200,
                r#"{"data":{"id":"msg_inp_q"}}"#,
            )
            .signal_response(Arc::clone(&posted)),
            stop().lose_response(),
            stop().lose_response(),
            stop().lose_response(),
            stop().lose_response(),
            // Durable truth: the input is still queued, not withdrawn.
            Script::json(
                "GET",
                "/api/session/ses_1/pending",
                200,
                r#"{"data":[{"type":"user","id":"msg_inp_q","sessionID":"ses_1"}]}"#,
            ),
            // The close stops the input the cancel could not.
            stop(),
            list_script(),
        ])
        .collect();
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        initialize_prompt_session(&mut stdin, &mut stdout, &cwd).await?;
        write_rpc(&mut stdin, prompt_frame(3, "ses_1", "queued")).await?;
        posted.notified().await;
        stdin
            .write_all(format!("{CANCEL_FIRST}\n").as_bytes())
            .await?;
        let unconfirmed = read_rpc_response(&mut stdout, 3).await?;
        assert_ne!(
            unconfirmed["result"]["stopReason"], "cancelled",
            "a cancel no stop confirmed was reported: {unconfirmed}"
        );
        let message = unconfirmed["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("still queued") && message.contains("may still run"),
            "{unconfirmed}"
        );
        close_prompt_session(&mut stdin, &mut stdout).await?;
        list_sessions(&mut stdin, &mut stdout).await
    })
    .await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    let requests = tokio::time::timeout(Duration::from_secs(10), server).await???;
    assert_eq!(
        requests
            .iter()
            .filter(|line| *line == "POST /api/session/ses_1/interrupt")
            .count(),
        5,
        "four unanswered stops, then the close's: {requests:?}"
    );
    Ok(())
}

/// The service commits a prompt but its answer is lost, and the repeat is
/// refused once the client has cancelled. The refusal says nothing of the
/// first send, so with every stop unanswered the turn reports an error, never
/// a cancel, and the close stops the input once more.
#[tokio::test]
async fn binary_acp_never_reports_cancelled_when_a_repeat_after_a_lost_answer_is_refused(
) -> TestResult {
    let root = Scratch::new("acp-refused-repeat")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    let (repeated, refuse) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let admit = |status| {
        Script::json(
            "POST",
            "/api/session/ses_1/prompt",
            status,
            r#"{"data":{"id":"$minted"}}"#,
        )
        .expect_json(serde_json::json!({"id":MINTED,"text":"committed","delivery":"steer"}))
    };
    let stop = || {
        Script::status("POST", "/api/session/ses_1/interrupt", 204)
            .expect_json(serde_json::json!({"resumePending":true,"inputID":MINTED}))
    };
    let scripts = new_session_scripts(&cwd, "ses_1")
        .into_iter()
        .chain([
            Script::sse_chunks_open("/api/event", vec![ACP_CONNECTED.into()])
                .require_header("x-grapt-approver: ses_1"),
            // Committed by the service; its answer never arrives.
            admit(200).lose_response(),
            // The repeat is refused, and says nothing of that admission.
            admit(409).hold_response(Arc::clone(&repeated), Arc::clone(&refuse)),
            stop().lose_response(),
            stop().lose_response(),
            stop().lose_response(),
            stop().lose_response(),
            // The close stops the input the cancel could not.
            stop(),
            list_script(),
        ])
        .collect();
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        initialize_prompt_session(&mut stdin, &mut stdout, &cwd).await?;
        write_rpc(&mut stdin, prompt_frame(3, "ses_1", "committed")).await?;
        repeated.notified().await;
        stdin
            .write_all(format!("{CANCEL_FIRST}\n").as_bytes())
            .await?;
        // The reader dispatches the cancel before it answers a later request.
        write_rpc(
            &mut stdin,
            serde_json::json!({"jsonrpc":"2.0", "id":9, "method":"unknown"}),
        )
        .await?;
        assert_eq!(
            read_rpc_response(&mut stdout, 9).await?["error"]["code"],
            -32601
        );
        refuse.notify_one();
        let prompt = read_rpc_response(&mut stdout, 3).await?;
        assert_ne!(
            prompt["result"]["stopReason"], "cancelled",
            "a refused repeat of a lost admission was reported cancelled: {prompt}"
        );
        let message = prompt["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("may still run"), "{prompt}");
        close_prompt_session(&mut stdin, &mut stdout).await?;
        list_sessions(&mut stdin, &mut stdout).await
    })
    .await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    let requests = tokio::time::timeout(Duration::from_secs(10), server).await???;
    assert_eq!(
        requests
            .iter()
            .filter(|line| *line == "POST /api/session/ses_1/interrupt")
            .count(),
        5,
        "four unanswered stops, then the close's: {requests:?}"
    );
    Ok(())
}

/// A close whose stop of the turn's queued input goes unanswered detaches
/// the Session all the same. Another window keeps that input runnable, so
/// the turn the detach ends reports an error, never a cancel.
#[tokio::test]
async fn binary_acp_close_with_an_unanswered_stop_never_reports_the_turn_cancelled() -> TestResult {
    let root = Scratch::new("acp-close-unanswered-stop")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    let posted = Arc::new(Notify::new());
    let (read, answer) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let stop = || {
        Script::status("POST", "/api/session/ses_1/interrupt", 204)
            .expect_json(serde_json::json!({"resumePending":true,"inputID":"msg_inp_q"}))
            .lose_response()
    };
    let scripts = new_session_scripts(&cwd, "ses_1")
        .into_iter()
        .chain([
            Script::sse_chunks_open("/api/event", vec![ACP_CONNECTED.into()])
                .require_header("x-grapt-approver: ses_1"),
            Script::json(
                "POST",
                "/api/session/ses_1/prompt",
                200,
                r#"{"data":{"id":"msg_inp_q"}}"#,
            )
            .signal_response(Arc::clone(&posted)),
            stop(),
            stop(),
            stop(),
            stop(),
            // The turn may ask durable truth before the detach ends it; the
            // answer never arrives, so the detach always decides.
            Script::json("GET", "/api/session/ses_1/pending", 200, r#"{"data":[]}"#)
                .hold_response(read, Arc::clone(&answer))
                .lose_response()
                .optional(),
            list_script(),
        ])
        .collect();
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        initialize_prompt_session(&mut stdin, &mut stdout, &cwd).await?;
        write_rpc(&mut stdin, prompt_frame(3, "ses_1", "queued")).await?;
        posted.notified().await;
        write_rpc(
            &mut stdin,
            serde_json::json!({
                "jsonrpc":"2.0", "id":5, "method":"session/close", "params":{"sessionId":"ses_1"}
            }),
        )
        .await?;
        let (closed, frames) = read_rpc_response_with_frames(&mut stdout, 5).await?;
        assert_eq!(closed["result"], serde_json::json!({}), "{closed}");
        let prompt = match frames.into_iter().find(|frame| frame["id"] == 3) {
            Some(prompt) => prompt,
            None => read_rpc_response(&mut stdout, 3).await?,
        };
        assert_ne!(
            prompt["result"]["stopReason"], "cancelled",
            "a close whose stop went unanswered reported the turn cancelled: {prompt}"
        );
        let message = prompt["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("may still run"), "{prompt}");
        answer.notify_one();
        list_sessions(&mut stdin, &mut stdout).await
    })
    .await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    let requests = tokio::time::timeout(Duration::from_secs(10), server).await???;
    assert_eq!(
        requests
            .iter()
            .filter(|line| *line == "POST /api/session/ses_1/interrupt")
            .count(),
        4,
        "the close's stop was asked until its attempts ran out: {requests:?}"
    );
    Ok(())
}

/// An uncancelled prompt's admission answer is lost after the service
/// committed it. The client never stops it (a steer may share its run): it
/// sends the same request again, the service reconciles it with the
/// admission it made, and the turn reports that input's real outcome.
#[tokio::test]
async fn binary_acp_reconciles_a_lost_admission_answer_without_stopping_it() -> TestResult {
    let root = Scratch::new("acp-lost-answer-reconciled")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    let admit = || {
        Script::json(
            "POST",
            "/api/session/ses_1/prompt",
            200,
            r#"{"data":{"id":"$minted"},"queued":{"reason":"busy"}}"#,
        )
        .expect_json(serde_json::json!({"id":MINTED,"text":"committed","delivery":"steer"}))
    };
    let scripts = new_session_scripts(&cwd, "ses_1")
        .into_iter()
        .chain([
            Script::sse_chunks_open("/api/event", vec![ACP_CONNECTED.into()])
                .require_header("x-grapt-approver: ses_1"),
            // Committed by the service; its answer never arrives.
            admit().lose_response(),
            // The exact repeat reconciles with that admission.
            admit(),
            list_script(),
        ])
        .collect();
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        initialize_prompt_session(&mut stdin, &mut stdout, &cwd).await?;
        write_rpc(&mut stdin, prompt_frame(3, "ses_1", "committed")).await?;
        let prompt = read_rpc_response(&mut stdout, 3).await?;
        assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");
        close_prompt_session(&mut stdin, &mut stdout).await?;
        list_sessions(&mut stdin, &mut stdout).await
    })
    .await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    let requests = tokio::time::timeout(Duration::from_secs(10), server).await???;
    assert!(
        !requests
            .iter()
            .any(|line| line == "POST /api/session/ses_1/interrupt"),
        "a prompt nobody cancelled was stopped after its answer was lost: {requests:?}"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|line| *line == "POST /api/session/ses_1/prompt")
            .count(),
        2,
        "the lost answer is reconciled by sending the same request again: {requests:?}"
    );
    Ok(())
}

fn no_pending(session: &str) -> Script {
    Script::json(
        "GET",
        format!("/api/session/{session}/pending"),
        200,
        r#"{"data":[]}"#,
    )
}

const QUEUED_PROMPT: &str = r#"{"data":{"id":"msg_inp_2"},"queued":{"reason":"busy"}}"#;

#[derive(Default)]
struct HeldCancels {
    prompt_arrived: Arc<Notify>,
    admit_prompt: Arc<Notify>,
    interrupt_arrived: Arc<Notify>,
    release_interrupts: Arc<Notify>,
}

impl HeldCancels {
    fn scripts(&self, cwd: &str, count: usize) -> Vec<Script> {
        (1..=count)
            .flat_map(|index| {
                let session = format!("ses_{index}");
                new_session_scripts(cwd, &session).into_iter().chain(
                    self.prompt_scripts(
                        &session,
                        Script::status("POST", format!("/api/session/{session}/interrupt"), 204)
                            .hold_response(
                                self.interrupt_arrived.clone(),
                                self.release_interrupts.clone(),
                            ),
                    ),
                )
            })
            .collect()
    }

    fn prompt_scripts(&self, session: &str, interrupt: Script) -> [Script; 3] {
        [
            Script::sse_chunks_open("/api/event", vec![ACP_CONNECTED.into()])
                .require_header(&format!("x-grapt-approver: {session}")),
            Script::json(
                "POST",
                format!("/api/session/{session}/prompt"),
                200,
                QUEUED_PROMPT,
            )
            .hold_response(self.prompt_arrived.clone(), self.admit_prompt.clone()),
            interrupt,
        ]
    }

    async fn cancel(
        &self,
        stdin: &mut tokio::process::ChildStdin,
        stdout: &mut BufReader<tokio::process::ChildStdout>,
        session: &str,
    ) -> TestResult {
        write_rpc(stdin, prompt_frame(4, session, "cancel this")).await?;
        self.prompt_arrived.notified().await;
        write_rpc(
            stdin,
            serde_json::json!({
                "jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":session}
            }),
        )
        .await?;
        // Ensure the reader dispatched the cancel before releasing prompt admission.
        write_rpc(
            stdin,
            serde_json::json!({"jsonrpc":"2.0", "id":5, "method":"unknown"}),
        )
        .await?;
        assert_eq!(read_rpc_response(stdout, 5).await?["error"]["code"], -32601);
        self.admit_prompt.notify_one();
        assert_eq!(
            read_rpc_response(stdout, 4).await?["result"]["stopReason"],
            "end_turn"
        );
        Ok(())
    }

    async fn fill(
        &self,
        stdin: &mut tokio::process::ChildStdin,
        stdout: &mut BufReader<tokio::process::ChildStdout>,
        cwd: &str,
        count: usize,
    ) -> TestResult {
        initialize_prompt_session(stdin, stdout, cwd).await?;
        for index in 1..=count {
            let session = format!("ses_{index}");
            if index != 1 {
                expect_new_session(stdin, stdout, cwd, &session).await?;
            }
            self.cancel(stdin, stdout, &session).await?;
            if index <= MAX_ACP_INFLIGHT {
                self.interrupt_arrived.notified().await;
            }
        }
        Ok(())
    }
}

async fn expect_new_session(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut BufReader<tokio::process::ChildStdout>,
    cwd: &str,
    session: &str,
) -> TestResult {
    write_rpc(
        stdin,
        serde_json::json!({
            "jsonrpc":"2.0", "id":3, "method":"session/new", "params":{"cwd":cwd,"mcpServers":[]}
        }),
    )
    .await?;
    assert_eq!(
        read_rpc_response(stdout, 3).await?["result"]["sessionId"],
        session
    );
    Ok(())
}

#[tokio::test]
async fn binary_acp_reads_session_new_and_eof_with_a_full_interrupt_queue() -> TestResult {
    let root = Scratch::new("acp-interrupt-overflow")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    let held = HeldCancels::default();
    let count = 2 * MAX_ACP_INFLIGHT + 2;
    let next = format!("ses_{}", count + 1);
    let mut scripts = held.scripts(&cwd, count);
    scripts.extend(new_session_scripts(&cwd, &next));
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(Duration::from_secs(20), async {
        held.fill(&mut stdin, &mut stdout, &cwd, count).await?;
        expect_new_session(&mut stdin, &mut stdout, &cwd, &next).await
    })
    .await??;
    drop(stdin);
    assert!(tokio::time::timeout(Duration::from_secs(1), child.wait())
        .await??
        .success());
    assert!(tokio::time::timeout(
        Duration::from_millis(100),
        held.interrupt_arrived.notified()
    )
    .await
    .is_err());
    // A cancel past the interrupt bound is refused before it marks its turn
    // cancelled, never accepted and then dropped.
    use tokio::io::AsyncReadExt;
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .ok_or("binary stderr pipe absent")?
        .read_to_string(&mut stderr)
        .await?;
    assert_eq!(stderr.matches("ACP cancel refused").count(), 2, "{stderr}");
    assert!(!stderr.contains("dropped"), "{stderr}");
    // End the fixture after the client has exited without any interrupt reply.
    server.abort();
    assert!(server.await.is_err_and(|error| error.is_cancelled()));
    Ok(())
}

#[tokio::test]
async fn binary_acp_close_waits_for_a_shared_interrupt_slot() -> TestResult {
    let root = Scratch::new("acp-shared-interrupt-limit")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    let held = HeldCancels::default();
    let closing = format!("ses_{}", MAX_ACP_INFLIGHT + 1);
    let close_arrived = Arc::new(Notify::new());
    let posted = Arc::new(Notify::new());
    let mut scripts = held.scripts(&cwd, MAX_ACP_INFLIGHT);
    scripts.extend(new_session_scripts(&cwd, &closing));
    // The closing client has its own input admitted, so its close owes a stop.
    scripts.extend([
        Script::sse_chunks_open("/api/event", vec![ACP_CONNECTED.into()])
            .require_header(&format!("x-grapt-approver: {closing}")),
        Script::json(
            "POST",
            format!("/api/session/{closing}/prompt"),
            200,
            r#"{"data":{"id":"msg_closing"}}"#,
        )
        .signal_response(posted.clone()),
        Script::status("POST", format!("/api/session/{closing}/interrupt"), 204)
            .signal_response(close_arrived.clone()),
    ]);
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(Duration::from_secs(20), async {
        held.fill(&mut stdin, &mut stdout, &cwd, MAX_ACP_INFLIGHT)
            .await?;
        expect_new_session(&mut stdin, &mut stdout, &cwd, &closing).await?;
        write_rpc(&mut stdin, prompt_frame(7, &closing, "close me")).await?;
        posted.notified().await;
        write_rpc(
            &mut stdin,
            serde_json::json!({
                "jsonrpc":"2.0", "id":6, "method":"session/close", "params":{"sessionId":closing}
            }),
        )
        .await?;
        assert!(
            tokio::time::timeout(Duration::from_millis(250), close_arrived.notified())
                .await
                .is_err(),
            "close reached HTTP while all interrupt replies were held"
        );
        held.release_interrupts.notify_waiters();
        close_arrived.notified().await;
        assert_eq!(
            read_rpc_response(&mut stdout, 6).await?["result"],
            serde_json::json!({})
        );
        server.await??;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    Ok(())
}

#[tokio::test]
async fn binary_acp_queues_interrupts_at_the_connection_limit() -> TestResult {
    let root = Scratch::new("acp-interrupt-limit")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    let held = HeldCancels::default();
    let surplus_arrived = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let sessions: Vec<_> = (1..=MAX_ACP_INFLIGHT + 1)
        .map(|n| format!("ses_{n}"))
        .collect();
    let mut scripts = Vec::new();
    for (index, session) in sessions.iter().enumerate() {
        let interrupt = Script::status("POST", format!("/api/session/{session}/interrupt"), 204);
        let interrupt = match index {
            0 => interrupt.hold_response(held.interrupt_arrived.clone(), release_first.clone()),
            MAX_ACP_INFLIGHT => interrupt.signal_response(surplus_arrived.clone()),
            _ => interrupt.hold_response(
                held.interrupt_arrived.clone(),
                held.release_interrupts.clone(),
            ),
        };
        scripts.extend(new_session_scripts(&cwd, session));
        scripts.extend(held.prompt_scripts(session, interrupt));
    }
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(Duration::from_secs(20), async {
        initialize_prompt_session(&mut stdin, &mut stdout, &cwd).await?;
        for (index, session) in sessions.iter().enumerate() {
            if index != 0 {
                expect_new_session(&mut stdin, &mut stdout, &cwd, session).await?;
            }
            held.cancel(&mut stdin, &mut stdout, session).await?;
            if index < MAX_ACP_INFLIGHT {
                held.interrupt_arrived.notified().await;
            }
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(250), surplus_arrived.notified())
                .await
                .is_err(),
            "the surplus interrupt reached HTTP with every slot occupied"
        );
        release_first.notify_one();
        surplus_arrived.notified().await;
        held.release_interrupts.notify_waiters();
        server.await??;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    Ok(())
}

#[tokio::test]
async fn binary_acp_same_write_cancel_resolves_before_the_later_handshake() -> TestResult {
    let root = Scratch::new("acp-cancel-before-later-handshake")?;
    let cwd = root
        .path()
        .to_str()
        .ok_or("fixture path is not Unicode")?
        .replace('\\', "/");
    let handshake_open = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let scripts = new_session_scripts(&cwd, "ses_1")
        .into_iter()
        .chain([
            Script::sse_chunks_open("/api/event", vec![])
                .signal_response(Arc::clone(&handshake_open))
                .defer_sse(Arc::clone(&release), ACP_CONNECTED.into()),
            Script::json("POST", "/api/session/ses_1/prompt", 200, QUEUED_PROMPT)
                .expect_json(serde_json::json!({"id":MINTED,"text":"second","delivery":"steer"})),
            list_script(),
        ])
        .collect();
    let (mut child, server) = binary_acp(&root, scripts).await?;
    let mut stdin = child.stdin.take().ok_or("binary stdin pipe absent")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("binary stdout pipe absent")?);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        initialize_prompt_session(&mut stdin, &mut stdout, &cwd).await?;
        let first = prompt_frame(3, "ses_1", "first");
        let second = prompt_frame(4, "ses_1", "second");
        stdin
            .write_all(format!("{first}\n{CANCEL_FIRST}\n{second}\n").as_bytes())
            .await?;
        handshake_open.notified().await;
        let cancelled = read_rpc_response(&mut stdout, 3).await?;
        assert_eq!(
            cancelled["result"]["stopReason"], "cancelled",
            "{cancelled}"
        );
        release.notify_one();
        let later = read_rpc_response(&mut stdout, 4).await?;
        assert_eq!(later["result"]["stopReason"], "end_turn", "{later}");
        close_prompt_session(&mut stdin, &mut stdout).await?;
        list_sessions(&mut stdin, &mut stdout).await
    })
    .await??;
    drop(stdin);
    assert!(child.wait().await?.success());
    server.await??;
    Ok(())
}

/// A file the 1 MiB read bound admits but no 256 KiB frame can carry must not
/// close the connection: the turn still reaches its terminal, and the file
/// that fits is still synchronized.
#[tokio::test]
async fn acp_edited_file_beyond_one_frame_skips_sync_and_keeps_the_connection() -> TestResult {
    let (terminal, frames, _, _) =
        duplex_run("acp-prompt-oversized", &"x".repeat(400 * 1024), true).await?;
    assert_eq!(terminal["result"]["stopReason"], "max_tokens", "{terminal}");
    let writes = frames
        .iter()
        .filter(|frame| {
            frame.get("method").and_then(serde_json::Value::as_str) == Some("fs/write_text_file")
        })
        .collect::<Vec<_>>();
    assert_eq!(writes.len(), 1, "only the fitting file is synchronized");
    assert_eq!(writes[0]["params"]["content"], "second contents");
    Ok(())
}

async fn observe_duplex_prompt(
    input: &mut tokio::io::DuplexStream,
    output: &mut BufReader<tokio::io::DuplexStream>,
    answer: bool,
) -> TestResult<(serde_json::Value, Vec<serde_json::Value>, bool)> {
    let mut frames = Vec::new();
    let mut duplicate_seen = false;
    let terminal = loop {
        let mut line = String::new();
        if output.read_line(&mut line).await? == 0 {
            return Err("ACP output closed before prompt terminal".into());
        }
        let value: serde_json::Value = serde_json::from_str(&line)?;
        if value.get("method").and_then(serde_json::Value::as_str)
            == Some("session/request_permission")
        {
            let id = value
                .get("id")
                .cloned()
                .ok_or("permission request id absent")?;
            frames.push(value);
            write_rpc(
                input,
                serde_json::json!({
                    "jsonrpc":"2.0", "method":"session/cancel",
                    "params":{"sessionId":"ses_1"}
                }),
            )
            .await?;
            write_rpc(
                input,
                serde_json::json!({
                    "jsonrpc":"2.0", "id":3, "method":"session/cancel",
                    "params":{"sessionId":"ses_1"}
                }),
            )
            .await?;
            if answer {
                write_rpc(
                    input,
                    serde_json::json!({
                        "jsonrpc":"2.0","id":id,
                        "result":{"outcome":{"outcome":"selected","optionId":"always"}}
                    }),
                )
                .await?;
            }
            continue;
        }
        if value.get("method").and_then(serde_json::Value::as_str) == Some("fs/write_text_file") {
            let id = value
                .get("id")
                .cloned()
                .ok_or("file write request id absent")?;
            frames.push(value);
            write_rpc(
                input,
                serde_json::json!({
                    "jsonrpc":"2.0","id":id,"result":{}
                }),
            )
            .await?;
            continue;
        }
        if value.get("id").and_then(serde_json::Value::as_i64) == Some(3) {
            if value.get("error").is_some() {
                assert_eq!(value["error"]["code"], -32600, "{value}");
                assert!(value["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("duplicate active request id")));
                duplicate_seen = true;
                continue;
            }
            break value;
        }
        frames.push(value);
        if frames.len() > 32 {
            return Err("ACP prompt exceeded the fixture frame bound".into());
        }
    };
    // This fixture exercises terminal projection and file delivery. Closing
    // mid-permission revokes the stream, covered separately in acp_close.
    write_rpc(
        input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":4, "method":"session/close",
            "params":{"sessionId":"ses_1"}
        }),
    )
    .await?;
    frames.push(read_rpc_response(output, 4).await?);
    Ok((terminal, frames, duplicate_seen))
}

fn assert_duplex_prompt(
    terminal: &serde_json::Value,
    frames: &[serde_json::Value],
    duplicate_seen: bool,
) -> TestResult {
    assert_eq!(terminal["result"]["stopReason"], "max_tokens", "{terminal}");
    assert!(duplicate_seen, "live duplicate request id was not refused");
    assert!(
        frames.iter().any(|frame| {
            frame.get("id").and_then(serde_json::Value::as_i64) == Some(4)
                && frame.get("result").is_some()
        }),
        "close failed after terminal delivery"
    );
    assert_eq!(terminal["result"]["usage"]["totalTokens"], 20);
    let rendered = serde_json::to_string(frames)?;
    assert!(rendered.contains("agent_thought_chunk"));
    assert!(rendered.contains("agent_message_chunk"));
    assert!(rendered.contains("tool_call_update"));
    assert!(
        !rendered.contains("foreign"),
        "foreign session event crossed the attachment boundary"
    );
    let writes = frames
        .iter()
        .filter(|frame| {
            frame.get("method").and_then(serde_json::Value::as_str) == Some("fs/write_text_file")
        })
        .collect::<Vec<_>>();
    assert_eq!(writes.len(), 2, "all edited files must be synchronized");
    assert!(writes
        .iter()
        .any(|frame| frame["params"]["content"] == "first contents"));
    assert!(writes
        .iter()
        .any(|frame| frame["params"]["content"] == "second contents"));
    Ok(())
}

fn new_session_scripts(cwd: &str, session_id: &str) -> [Script; 6] {
    let encoded_cwd = encode_query_component(cwd);
    let query = format!("?location%5Bdirectory%5D={encoded_cwd}");
    let default = r#"{"data":{"providerID":"vendor","id":"model","variant":"high"}}"#;
    let models = r#"{"data":[{"providerID":"vendor","id":"model","name":"Model","enabled":true,"variants":[{"id":"high"}]}]}"#;
    let agents = r#"{"data":[{"id":"build","name":"Build","mode":"primary","hidden":false}]}"#;
    let empty = r#"{"data":[]}"#;
    let session = format!(
        r#"{{"data":{{"id":"{session_id}","title":"ACP","location":{{"directory":"{cwd}"}},"agent":"build","model":{{"providerID":"vendor","id":"model","variant":"high"}}}}}}"#
    );

    [
        Script::json("GET", format!("/api/model/default{query}"), 200, default),
        Script::json("GET", format!("/api/model{query}"), 200, models),
        Script::json("GET", format!("/api/agent{query}"), 200, agents),
        Script::json("GET", format!("/api/command{query}"), 200, empty),
        Script::json("GET", format!("/api/skill{query}"), 200, empty),
        Script::json("POST", "/api/session", 200, &session).expect_json(serde_json::json!({
            "location":{"directory":cwd},
            "agent":"build",
            "model":{"providerID":"vendor","id":"model","variant":"high"}
        })),
    ]
}

fn duplex_script(
    cwd: &str,
    first: &std::path::Path,
    second: &std::path::Path,
    answer: bool,
) -> Vec<Script> {
    let sse = duplex_events(first, second);
    new_session_scripts(cwd, "ses_1")
        .into_iter()
        .chain([
            // Promotion reads history for MCP notices before the terminal lookup.
            Script::json(
                "GET",
                "/api/session/ses_1/message?order=desc&limit=50",
                200,
                r#"{"data":[]}"#,
            ),
            Script::sse("GET", "/api/event", &sse).require_header("x-grapt-approver: ses_1"),
            Script::json(
                "POST",
                "/api/session/ses_1/prompt",
                200,
                r#"{"data":{"id":"msg_inp_1"}}"#,
            )
            .expect_json(serde_json::json!({
                "id":MINTED,"text":"hello","delivery":"steer",
                "files":[
                    {"uri":"file:///work/input.txt","name":"input.txt"},
                    {"uri":"data:image/png;base64,AA==","name":"pixel.png"}
                ]
            })),
        ])
        .chain(answer.then(|| {
            Script::status("POST", "/api/session/ses_1/permission/per_1/reply", 204)
                .expect_json(serde_json::json!({"reply":"always"}))
        }))
        .chain([
            Script::status("POST", "/api/session/ses_1/interrupt", 204),
            Script::status("POST", "/api/session/ses_1/form/frm_1/cancel", 204)
                .expect_json(serde_json::json!({})),
            Script::json(
                "GET",
                "/api/session/ses_1/message/msg_1",
                200,
                r#"{"data":{"finish":"length"}}"#,
            ),
        ])
        .collect()
}

fn duplex_events(first: &std::path::Path, second: &std::path::Path) -> String {
    let mut event_values = vec![serde_json::json!({
        "type":"server.connected", "id":"evt_connected", "data":{}
    })];
    let live = |kind: &str, id: &str, data: serde_json::Value| serde_json::json!({"type":kind,"id":id,"created":1.0,"data":data});
    event_values.extend(duplex_pre_promotion());
    event_values.extend([
        duplex_durable(
            "session.input.promoted",
            "evt_promoted",
            "ses_1",
            3,
            1,
            serde_json::json!({"sessionID":"ses_1","inputID":"msg_inp_1"}),
        ),
        duplex_durable(
            "session.execution.started",
            "evt_execution_started",
            "ses_1",
            4,
            1,
            serde_json::json!({"sessionID":"ses_1","executionID":"exe_1"}),
        ),
        duplex_durable(
            "session.step.started",
            "evt_step",
            "ses_1",
            5,
            1,
            serde_json::json!({"sessionID":"ses_1","assistantMessageID":"msg_1"}),
        ),
        live(
            "session.text.delta",
            "evt_foreign",
            serde_json::json!({"sessionID":"ses_foreign","assistantMessageID":"msg_x","ordinal":0,"delta":"foreign"}),
        ),
    ]);
    event_values.extend(duplex_tool_opening());
    event_values.extend([
        duplex_durable(
            "form.created",
            "evt_form",
            "ses_1",
            9,
            2,
            serde_json::json!({"form":{"id":"frm_1","sessionID":"ses_1"}}),
        ),
        live(
            "session.reasoning.delta",
            "evt_reasoning",
            serde_json::json!({"sessionID":"ses_1","assistantMessageID":"msg_1","ordinal":0,"delta":"thinking"}),
        ),
        live(
            "session.text.delta",
            "evt_text",
            serde_json::json!({"sessionID":"ses_1","assistantMessageID":"msg_1","ordinal":0,"delta":"answer"}),
        ),
        live(
            "session.usage.updated",
            "evt_usage",
            serde_json::json!({"sessionID":"ses_1","tokens":{"input":3,"output":4,"reasoning":2,"cache":{"read":5,"write":6}}}),
        ),
        duplex_durable(
            "session.tool.success",
            "evt_tool_success",
            "ses_1",
            10,
            2,
            serde_json::json!({
                "sessionID":"ses_1","assistantMessageID":"msg_1","callID":"call_1",
                "content":[{"type":"text","text":"edited"}],
                "metadata":{"files":[{"file":first},{"file":second}]},"executed":true
            }),
        ),
        duplex_durable(
            "session.execution.succeeded",
            "evt_terminal",
            "ses_1",
            11,
            1,
            serde_json::json!({"sessionID":"ses_1"}),
        ),
    ]);
    event_values
        .into_iter()
        .map(|value| format!("event: message\r\ndata: {value}"))
        .collect::<Vec<_>>()
        .join("\r\n\r\n")
        + "\r\n\r\n"
}

/// Earlier-turn events arriving while this ACP prompt is still queued must
/// neither hijack its permission prompt nor cancel its active form.
fn duplex_pre_promotion() -> [serde_json::Value; 2] {
    [
        duplex_durable(
            "permission.asked",
            "evt_pre_permission",
            "ses_1",
            1,
            2,
            serde_json::json!({"sessionID":"ses_1","id":"per_earlier","action":"edit","source":{"callID":"call_earlier"},"resources":["other.txt"]}),
        ),
        duplex_durable(
            "form.created",
            "evt_pre_form",
            "ses_1",
            2,
            2,
            serde_json::json!({"form":{"id":"frm_earlier","sessionID":"ses_1"}}),
        ),
    ]
}

fn duplex_tool_opening() -> [serde_json::Value; 3] {
    [
        duplex_durable(
            "session.tool.input.started",
            "evt_tool_input",
            "ses_1",
            6,
            1,
            serde_json::json!({"sessionID":"ses_1","assistantMessageID":"msg_1","callID":"call_1","name":"edit"}),
        ),
        duplex_durable(
            "session.tool.called",
            "evt_tool_called",
            "ses_1",
            7,
            1,
            serde_json::json!({"sessionID":"ses_1","assistantMessageID":"msg_1","callID":"call_1","input":{"path":"first.txt"}}),
        ),
        duplex_durable(
            "permission.asked",
            "evt_permission",
            "ses_1",
            8,
            2,
            serde_json::json!({"sessionID":"ses_1","id":"per_1","action":"edit","source":{"callID":"call_1"},"resources":["first.txt","*"]}),
        ),
    ]
}

pub(super) fn duplex_durable(
    kind: &str,
    id: &str,
    session_id: &str,
    seq: u64,
    version: u8,
    data: serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "type":kind, "id":id, "created":1.0,
        "durable":{"aggregateID":session_id,"seq":seq,"version":version},
        "data":data
    })
}

/// ACP `session/fork` decodes the fork response as the typed `Session.Info`
/// (`ApiClient::fork_session`): a malformed record, missing its required
/// fields, is refused with the named decode error before anything else is
/// requested, never read loosely.
#[tokio::test]
async fn acp_fork_refuses_a_malformed_fork_record_by_name() -> TestResult {
    let cwd = if cfg!(windows) {
        "C:/acp-fork"
    } else {
        "/acp-fork"
    };
    let parent = format!(
        r#"{{"data":{{"id":"ses_parent","title":"Parent","location":{{"directory":"{cwd}"}},"agent":"build"}}}}"#
    );
    let malformed = format!(
        r#"{{"data":{{"id":"ses_child","title":"Child","location":{{"directory":"{cwd}"}},"agent":"build"}}}}"#
    );
    let mut scripts = Vec::from(new_session_scripts(cwd, "ses_unused"));
    scripts.pop();
    scripts.extend([
        Script::json("GET", "/api/session/ses_parent", 200, &parent),
        Script::json("POST", "/api/session/ses_parent/fork", 200, &malformed),
    ]);
    let (endpoint, server) = spawn_server(scripts).await?;
    let (agent_input, mut client_input) = tokio::io::duplex(65_536);
    let (agent_output, client_output) = tokio::io::duplex(65_536);
    let task = tokio::spawn(serve_acp(
        client(&endpoint)?,
        agent_input,
        agent_output,
        tokio::io::sink(),
        CliLimits::production(),
    ));
    let mut output = BufReader::new(client_output);
    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize",
            "params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"fixture","version":"1"}}
        }),
    )
    .await?;
    assert!(read_rpc_response(&mut output, 1)
        .await?
        .get("error")
        .is_none());
    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":2, "method":"session/fork",
            "params":{"sessionId":"ses_parent","cwd":cwd,"mcpServers":[]}
        }),
    )
    .await?;
    let refused = read_rpc_response(&mut output, 2).await?;
    let message = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("ordinary API request failed")
            && message.contains("not the expected versioned DTO"),
        "CCM121 a malformed fork record was not refused by the typed decode: {refused}"
    );
    drop(client_input);
    task.await??;
    assert_eq!(
        server
            .await??
            .into_iter()
            .filter(|request| request.contains("/api/session"))
            .collect::<Vec<_>>(),
        [
            "GET /api/session/ses_parent",
            "POST /api/session/ses_parent/fork",
        ],
        "CCM121 the ACP fork read a malformed record and went on"
    );
    Ok(())
}

#[tokio::test]
async fn acp_fork_refuses_mismatched_cwd_before_creating_child_session() -> TestResult {
    let (parent_cwd, wrong_cwd) = if cfg!(windows) {
        (
            format!("{}:/acp-fork-parent", 'C'),
            format!("{}:/acp-fork-other", 'C'),
        )
    } else {
        ("/acp-fork-parent".to_owned(), "/acp-fork-other".to_owned())
    };
    let parent = format!(
        r#"{{"data":{{"id":"ses_parent","title":"Parent","location":{{"directory":"{parent_cwd}"}},"agent":"build"}}}}"#
    );
    let (endpoint, server) = spawn_server(vec![Script::json(
        "GET",
        "/api/session/ses_parent",
        200,
        &parent,
    )])
    .await?;
    let (agent_input, mut client_input) = tokio::io::duplex(65_536);
    let (agent_output, client_output) = tokio::io::duplex(65_536);
    let task = tokio::spawn(serve_acp(
        client(&endpoint)?,
        agent_input,
        agent_output,
        tokio::io::sink(),
        CliLimits::production(),
    ));
    let mut output = BufReader::new(client_output);
    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize",
            "params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"fixture","version":"1"}}
        }),
    )
    .await?;
    assert!(read_rpc_response(&mut output, 1)
        .await?
        .get("error")
        .is_none());
    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":2, "method":"session/fork",
            "params":{"sessionId":"ses_parent","cwd":wrong_cwd,"mcpServers":[]}
        }),
    )
    .await?;
    let refused = read_rpc_response(&mut output, 2).await?;
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    drop(client_input);
    task.await??;
    assert_eq!(
        server.await??,
        ["GET /api/session/ses_parent"],
        "rejected fork must not call POST /fork and persist an orphan child"
    );
    Ok(())
}

#[tokio::test]
async fn acp_unattached_close_does_not_interrupt_another_clients_session() -> TestResult {
    let (endpoint, server) = spawn_server(vec![]).await?;
    let (agent_input, mut client_input) = tokio::io::duplex(65_536);
    let (agent_output, client_output) = tokio::io::duplex(65_536);
    let task = tokio::spawn(serve_acp(
        client(&endpoint)?,
        agent_input,
        agent_output,
        tokio::io::sink(),
        CliLimits::production(),
    ));
    let mut output = BufReader::new(client_output);
    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize",
            "params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"fixture","version":"1"}}
        }),
    )
    .await?;
    assert!(read_rpc_response(&mut output, 1)
        .await?
        .get("error")
        .is_none());
    write_rpc(
        &mut client_input,
        serde_json::json!({
            "jsonrpc":"2.0", "id":2, "method":"session/close",
            "params":{"sessionId":"ses_other_client"}
        }),
    )
    .await?;
    let closed = read_rpc_response(&mut output, 2).await?;
    assert!(closed.get("error").is_none(), "{closed}");
    drop(client_input);
    task.await??;
    assert_eq!(
        server.await??,
        Vec::<String>::new(),
        "unattached session/close must not interrupt another client's session"
    );
    Ok(())
}
