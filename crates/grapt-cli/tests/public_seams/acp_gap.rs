//! A real shipped ACP process recovering from finite ordinary HTTP streams.
use super::*;
use serde_json::{json, Value};

#[path = "acp_gap/live_tool.rs"]
mod live_tool;

/// Cross-compiled witnesses receive their exact staged CLI path explicitly.
fn binary() -> PathBuf {
    let path = std::env::var_os("GRAPT_ACP_GAP_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_grapt-cli")));
    assert!(
        path.is_file(),
        "ACP witness binary is absent: {}",
        path.display()
    );
    path
}

fn live(kind: &str, data: Value) -> Value {
    json!({"type":kind,"id":"evt_gap","created":1.0,"data":data})
}
fn durable(kind: &str, seq: u64, version: u8, data: Value) -> Value {
    json!({"type":kind,"id":format!("evt_{seq}"),"created":1.0,
        "durable":{"aggregateID":"ses_1","seq":seq,"version":version},"data":data})
}
fn sse(events: Vec<Value>) -> String {
    events
        .into_iter()
        .map(|event| format!("event: message\ndata: {event}\n\n"))
        .collect()
}

#[tokio::test]
async fn binary_acp_drop_recovers_ordered_parts_and_tools_once() -> TestResult {
    recover(GapScenario::Drop).await
}
#[tokio::test]
async fn binary_acp_double_drop_holds_display_and_keeps_controls_live() -> TestResult {
    recover(GapScenario::DoubleDrop).await
}
#[tokio::test]
async fn binary_acp_history_prefix_mismatch_is_a_fault() -> TestResult {
    recover(GapScenario::CorruptHistory).await
}

/// A retried attempt writes its text block afresh: the abandoned attempt's
/// delivered text must not be checked against the retry's history.
#[tokio::test]
async fn binary_acp_retried_text_block_restarts_its_delivered_prefix() -> TestResult {
    recover(GapScenario::Retried).await
}

/// The retry restarted its block while the stream was rebinding: the reported
/// retry, not a live restart, admits the rewritten history.
#[tokio::test]
async fn binary_acp_retry_reported_during_a_rebind_restarts_its_block() -> TestResult {
    recover(GapScenario::RetriedDuringRebind).await
}

/// The session already settled when the rebind looked: the retry the new
/// stream already holds is read before history is.
#[tokio::test]
async fn binary_acp_retry_queued_when_the_turn_settles_restarts_its_block() -> TestResult {
    recover(GapScenario::RetryQueuedAtSettle).await
}

/// The backoff ended before the rebind: the new stream already holds the
/// block's restart, not the retry status, when the turn settles.
#[tokio::test]
async fn binary_acp_block_restart_queued_when_the_turn_settles_restarts_it() -> TestResult {
    recover(GapScenario::RestartQueuedAtSettle).await
}

/// A context preparation retry discards no provider output, so history that
/// disagrees with delivered text is still a fault.
#[tokio::test]
async fn binary_acp_preparation_retry_does_not_excuse_a_prefix_fault() -> TestResult {
    recover(GapScenario::PreparationRetryDuringRebind).await
}

#[tokio::test]
async fn binary_acp_pending_overflow_recovers_before_the_stream_reaches_eof() -> TestResult {
    recover(GapScenario::Overflow).await
}

#[tokio::test]
async fn binary_acp_completed_file_sync_is_not_repeated_after_a_gap() -> TestResult {
    recover(GapScenario::CompletedFile).await
}

#[tokio::test]
async fn binary_acp_gap_refuses_an_invalid_permission_id_before_asking_the_editor() -> TestResult {
    recover(GapScenario::InvalidPermission).await
}

async fn recover(scenario: GapScenario) -> TestResult {
    let root = Scratch::new("acp-gap-host")?;
    let cwd = root.path().to_string_lossy().replace('\\', "/");
    let pid = std::process::id();
    let build = "acp-gap-host";
    std::fs::write(root.path().join("target.txt"), "written once")?;
    let flood_ready = std::sync::Arc::new(tokio::sync::Notify::new());
    let scripts = gap_script(&cwd, pid, build, scenario, &flood_ready)?;
    let (endpoint, server) = spawn_server(scripts).await?;
    write_discovery_fixture(root.path(), pid, &endpoint, build)?;
    let mut child = tokio::process::Command::new(binary())
        .args(["acp", "--service"])
        .arg(root.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child.stdin.take().ok_or("ACP stdin missing")?;
    let mut output = BufReader::new(child.stdout.take().ok_or("ACP stdout missing")?);
    for (id, method, params) in [
        (
            1,
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{"fs":{"writeTextFile":(scenario == GapScenario::CompletedFile)}}}),
        ),
        (2, "session/new", json!({"cwd":cwd,"mcpServers":[]})),
    ] {
        write_rpc(
            &mut input,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .await?;
        let response = read_host(&mut output, &mut input, id, None).await?.response;
        assert!(response.get("error").is_none(), "{response}");
    }
    write_rpc(&mut input,json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"ses_1","prompt":[{"type":"text","text":"hello"}]}})).await?;
    let HostRead {
        response,
        updates,
        writes,
        prompts,
    } = read_host(
        &mut output,
        &mut input,
        3,
        (scenario == GapScenario::Overflow).then_some(flood_ready.as_ref()),
    )
    .await?;
    drop(input);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
            .await
            .map_err(|error| format!("ACP child exit after stdin EOF exceeded 10s: {error}"))??
            .success()
    );
    let requests = tokio::time::timeout(std::time::Duration::from_secs(15), server)
        .await
        .map_err(|error| format!("ACP scripted server join exceeded 15s: {error}"))???;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /api/session/ses_1/prompt"))
            .count(),
        1
    );
    if scenario == GapScenario::InvalidPermission {
        assert_refused_before_prompt(&response, &prompts, &requests);
        return Ok(());
    }
    if matches!(
        scenario,
        GapScenario::CorruptHistory | GapScenario::PreparationRetryDuringRebind
    ) {
        assert_prefix_fault(&response);
        return Ok(());
    }
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    if scenario.restarts() {
        assert_restart_notice(&updates);
        return Ok(());
    }
    verify_updates(
        root.path(),
        &updates,
        &writes,
        scenario == GapScenario::CompletedFile,
    )?;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.contains("permission/per_1/reply"))
            .count(),
        usize::from(scenario == GapScenario::DoubleDrop)
    );
    Ok(())
}

/// History that disagrees with delivered text, with no retry reported, fails
/// the prompt by name.
fn assert_prefix_fault(response: &Value) {
    assert!(
        response["error"]["message"]
            .as_str()
            .is_some_and(|text| text.contains("prefix disagrees")),
        "{response}"
    );
}

/// The client was told where the retried attempt's text starts again.
fn assert_restart_notice(updates: &[Value]) {
    assert!(
        updates.iter().any(|update| update["content"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("response restarts"))),
        "{updates:?}"
    );
}

/// A malformed pending id fails the prompt by name, before the editor is
/// asked and before any reply reaches the service.
fn assert_refused_before_prompt(response: &Value, prompts: &[Value], requests: &[String]) {
    assert!(
        response["error"]["message"]
            .as_str()
            .is_some_and(|text| text.contains("not a valid permission id")),
        "{response}"
    );
    assert!(prompts.is_empty(), "the editor was asked about {prompts:?}");
    assert!(
        !requests
            .iter()
            .any(|request| request.contains("/permission/")),
        "{requests:?}"
    );
}

fn verify_updates(
    root: &Path,
    updates: &[Value],
    writes: &[Value],
    completed_file: bool,
) -> TestResult {
    let observed = updates
        .iter()
        .map(|update| match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk" | "agent_thought_chunk") => format!(
                "{}:{}",
                update["sessionUpdate"].as_str().unwrap_or_default(),
                update["content"]["text"].as_str().unwrap_or_default()
            ),
            _ => format!(
                "{}:{}:{}",
                update["sessionUpdate"].as_str().unwrap_or_default(),
                update["toolCallId"].as_str().unwrap_or_default(),
                update["status"].as_str().unwrap_or_default()
            ),
        })
        .collect::<Vec<_>>();
    let mut expected = vec![
        "agent_thought_chunk:think",
        "agent_message_chunk:pré",
        "tool_call:call_1:pending",
        "agent_thought_chunk:ing",
        "agent_message_chunk:fix",
        "tool_call_update:call_1:completed",
        "agent_message_chunk:after",
        "tool_call:call_2:pending",
        "tool_call_update:call_2:failed",
        "agent_thought_chunk:done",
    ];
    if completed_file {
        let final_update = expected.remove(5);
        expected.insert(3, final_update);
        assert_eq!(writes.len(), 1, "completed file synchronization repeated");
        assert_eq!(writes[0]["content"], "written once");
        let path = writes[0]["path"].as_str().ok_or("file sync path absent")?;
        assert_eq!(
            std::fs::canonicalize(path)?,
            std::fs::canonicalize(root.join("target.txt"))?
        );
    } else {
        assert!(writes.is_empty(), "unexpected client file effect");
    }
    assert_eq!(
        observed, expected,
        "lost, duplicated or reordered ACP output"
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GapScenario {
    Drop,
    DoubleDrop,
    CorruptHistory,
    Overflow,
    CompletedFile,
    InvalidPermission,
    Retried,
    RetriedDuringRebind,
    RetryQueuedAtSettle,
    RestartQueuedAtSettle,
    PreparationRetryDuringRebind,
}

impl GapScenario {
    /// The scenarios whose history rewrote a delivered block after a witnessed
    /// restart: the client is told the answer restarts.
    fn restarts(self) -> bool {
        matches!(
            self,
            Self::Retried
                | Self::RetriedDuringRebind
                | Self::RetryQueuedAtSettle
                | Self::RestartQueuedAtSettle
        )
    }
}

fn history_read(history: &str) -> Script {
    Script::json(
        "GET",
        "/api/session/ses_1/message?order=desc&limit=50",
        200,
        history,
    )
}

fn gap_script(
    cwd: &str,
    pid: u32,
    build: &str,
    scenario: GapScenario,
    flood_ready: &std::sync::Arc<tokio::sync::Notify>,
) -> TestResult<Vec<Script>> {
    let double = scenario == GapScenario::DoubleDrop;
    let rebind = rebind_stream(scenario);
    let live_terminal = rebind.as_ref().is_some_and(|(_, live)| *live);
    let corrupt = scenario == GapScenario::CorruptHistory || rebind.is_some();
    let overflow = scenario == GapScenario::Overflow;
    let completed_file = scenario == GapScenario::CompletedFile;
    let query = format!("?location%5Bdirectory%5D={}", encode_query_component(cwd));
    let health = json!({"schema":"secode.api.health.v1","pid":pid,"build":build,
        "environment":"test","service_instance":"instance-live"});
    let session = json!({"data":{"id":"ses_1","title":"ACP","location":{"directory":cwd},
        "agent":"build","model":{"providerID":"vendor","id":"model","variant":"high"}}});
    let (first, mut second) = gap_streams(double, completed_file, scenario == GapScenario::Retried);
    if let Some((stream, _)) = rebind {
        second = stream;
    }
    let history = gap_history(corrupt, completed_file).to_string();
    let first_stream = if overflow {
        let (connected_chunk, prefix) = first
            .split_once("\n\n")
            .ok_or("first connected frame missing")?;
        // Compact recognized frames exceed the 64-pending bound within one
        // ordinary receive buffer. The host releases them after its prefix.
        let flood = sse((0..80)
            .map(|_| json!({"type":"server.connected","id":"evt_flood","data":{}}))
            .collect());
        Script::sse_chunks_open(
            "/api/event",
            vec![format!("{connected_chunk}\n\n"), prefix.to_owned()],
        )
        .defer_sse(std::sync::Arc::clone(flood_ready), flood)
    } else {
        Script::sse("GET", "/api/event", &first)
    };
    let mut scripts = catalog_scripts(&query, &health);
    scripts.extend([
        Script::json("POST", "/api/session", 200, &session.to_string()),
        first_stream,
        Script::json(
            "POST",
            "/api/session/ses_1/prompt",
            200,
            r#"{"data":{"id":"msg_inp_1"}}"#,
        ),
        Script::json(
            "GET",
            "/api/session/ses_1/message?order=desc&limit=50",
            200,
            r#"{"data":[]}"#,
        ),
        Script::sse("GET", "/api/event", &second).require_windows_closed(),
        Script::json(
            "GET",
            "/api/session/ses_1/permission",
            200,
            if scenario == GapScenario::InvalidPermission {
                r#"{"data":[{"id":"bogus_1","status":"pending","action":"edit","source":{"callID":"call_2"},"resources":["target.txt"]}]}"#
            } else {
                r#"{"data":[]}"#
            },
        ),
    ]);
    // The refused id ends the prompt before anything else is read.
    if scenario == GapScenario::InvalidPermission {
        return Ok(scripts);
    }
    scripts.push(Script::json(
        "GET",
        "/api/session/active",
        200,
        if double || live_terminal {
            r#"{"data":{"ses_1":{"type":"running"}}}"#
        } else {
            r#"{"data":{}}"#
        },
    ));
    // A started prompt whose run still goes on after a gap first reads
    // history: no later user input has taken that run from it.
    if double || live_terminal {
        scripts.push(history_read(&history));
    }
    if double {
        scripts.extend([
        Script::status("POST","/api/session/ses_1/permission/per_1/reply",204).expect_json(json!({"reply":"reject"})),
        Script::status("POST","/api/session/ses_1/form/frm_1/cancel",204),
        Script::sse("GET","/api/event",&sse(vec![connected_event()])),
        // Seeing the same permission again must not ask or grant again.
        Script::json("GET","/api/session/ses_1/permission",200,r#"{"data":[{"id":"per_1","status":"pending","action":"edit","source":{"callID":"call_2"},"resources":["target.txt"]}]}"#),
        Script::json("GET","/api/session/active",200,r#"{"data":{}}"#),
    ]);
    }
    scripts.push(history_read(&history));
    // The final message is read only by a turn that ends.
    if scenario == GapScenario::RetriedDuringRebind {
        scripts.push(Script::json(
            "GET",
            "/api/session/ses_1/message/msg_1",
            200,
            r#"{"data":{"finish":"stop"}}"#,
        ));
    }
    Ok(scripts)
}

/// For a scenario whose history rewrote the delivered block, the stream after
/// the rebind, and whether the turn still runs there with its terminal to come.
fn rebind_stream(scenario: GapScenario) -> Option<(String, bool)> {
    let (reason, live_terminal) = match scenario {
        GapScenario::RetriedDuringRebind => ("transport", true),
        GapScenario::RetryQueuedAtSettle => ("transport", false),
        GapScenario::PreparationRetryDuringRebind => ("context_preparation", true),
        GapScenario::RestartQueuedAtSettle => {
            let restart = durable(
                "session.text.started",
                5,
                1,
                json!({"sessionID":"ses_1","assistantMessageID":"msg_1","ordinal":0}),
            );
            return Some((sse(vec![connected_event(), restart]), false));
        }
        _ => return None,
    };
    Some((rebind_retry_stream(reason, live_terminal), live_terminal))
}

/// The stream after the rebind: the service's retry status for `reason`,
/// then, while the turn still runs, its terminal; never a restart of the
/// block the client already holds.
fn rebind_retry_stream(reason: &str, live_terminal: bool) -> String {
    let mut events = vec![
        connected_event(),
        live(
            "session.status",
            json!({"sessionID":"ses_1","status":{"type":"retry","attempt":1,
                "message":"Retrying automatically.","next":1,
                "action":{"reason":reason,"provider":"vendor","title":"Automatic retry",
                    "message":"Wait automatically; Esc interrupts.","label":"Wait"}}}),
        ),
    ];
    if live_terminal {
        events.push(durable(
            "session.execution.succeeded",
            5,
            1,
            json!({"sessionID":"ses_1","executionID":"exe_1"}),
        ));
    }
    sse(events)
}

/// The service probes and catalogs an ACP session reads before it prompts.
fn catalog_scripts(query: &str, health: &Value) -> Vec<Script> {
    vec![
        Script::json("GET", "/api/health", 200, &health.to_string()),
        Script::json(
            "GET",
            format!("/api/model/default{query}"),
            200,
            r#"{"data":{"providerID":"vendor","id":"model","variant":"high"}}"#,
        ),
        Script::json(
            "GET",
            format!("/api/model{query}"),
            200,
            r#"{"data":[{"providerID":"vendor","id":"model","name":"Model","enabled":true,"variants":[{"id":"high"}]}]}"#,
        ),
        Script::json(
            "GET",
            format!("/api/agent{query}"),
            200,
            r#"{"data":[{"id":"build","name":"Build","mode":"primary","hidden":false}]}"#,
        ),
        Script::json("GET", format!("/api/command{query}"), 200, r#"{"data":[]}"#),
        Script::json("GET", format!("/api/skill{query}"), 200, r#"{"data":[]}"#),
    ]
}

fn connected_event() -> Value {
    json!({"type":"server.connected","id":"evt_connected","data":{}})
}

fn gap_streams(double: bool, completed_file: bool, retried: bool) -> (String, String) {
    let connected = connected_event();
    let mut first_events = vec![
        connected.clone(),
        durable(
            "session.input.promoted",
            1,
            1,
            json!({"sessionID":"ses_1","inputID":"msg_inp_1"}),
        ),
        durable(
            "session.step.started",
            2,
            1,
            json!({"sessionID":"ses_1","assistantMessageID":"msg_1"}),
        ),
        live(
            "session.reasoning.delta",
            json!({"sessionID":"ses_1","assistantMessageID":"msg_1","ordinal":0,"delta":"think"}),
        ),
    ];
    let mut tool_seq = 3;
    if retried {
        // The first attempt's text, then the retry starting the block again.
        first_events.extend([
            live(
                "session.text.delta",
                json!({"sessionID":"ses_1","assistantMessageID":"msg_1","ordinal":0,"delta":"x"}),
            ),
            durable(
                "session.text.started",
                3,
                1,
                json!({"sessionID":"ses_1","assistantMessageID":"msg_1","ordinal":0}),
            ),
        ]);
        tool_seq = 4;
    }
    first_events.extend([
        live(
            "session.text.delta",
            json!({"sessionID":"ses_1","assistantMessageID":"msg_1","ordinal":0,"delta":"pré"}),
        ),
        durable(
            "session.tool.input.started",
            tool_seq,
            1,
            json!({"sessionID":"ses_1","assistantMessageID":"msg_1","callID":"call_1","name":"read"}),
        ),
    ]);
    if completed_file {
        let completion = durable(
            "session.tool.success",
            4,
            2,
            json!({"sessionID":"ses_1","assistantMessageID":"msg_1","callID":"call_1",
                "content":[{"type":"text","text":"result"}],
                "metadata":{"files":[{"file":"target.txt"}]},"executed":true}),
        );
        // Duplicate live completion and later identical canonical history must
        // retain the one completed update and one client file-write request.
        first_events.extend([completion.clone(), completion]);
    }
    let first = sse(first_events);
    let second = if double {
        sse(vec![
            connected.clone(),
            live(
                "session.text.delta",
                json!({"sessionID":"ses_1","assistantMessageID":"msg_1","ordinal":0,"delta":"DO NOT DISPLAY"}),
            ),
            durable(
                "session.tool.success",
                4,
                2,
                json!({"sessionID":"ses_1","assistantMessageID":"msg_1","callID":"call_1","content":[{"type":"text","text":"DO NOT DISPLAY"}],"metadata":{},"executed":true}),
            ),
            durable(
                "permission.asked",
                5,
                2,
                json!({"sessionID":"ses_1","id":"per_1","action":"edit","source":{"callID":"call_2"},"resources":["target.txt"]}),
            ),
            durable(
                "form.created",
                6,
                2,
                json!({"form":{"id":"frm_1","sessionID":"ses_1"}}),
            ),
        ])
    } else {
        sse(vec![connected.clone()])
    };
    (first, second)
}

fn gap_history(corrupt: bool, completed_file: bool) -> Value {
    let mut history = json!({"data":[
        {"type":"assistant","id":"msg_1","finish":"stop","content":[
            {"type":"reasoning","text":"thinking"},
            {"type":"text","text":if corrupt { "different" } else { "préfix" }},
            {"type":"tool","id":"call_1","name":"read","state":{"status":"completed","input":{"path":"target.txt"},"content":[{"type":"text","text":"result"}],"metadata":{}}},
            {"type":"text","text":"after"},
            {"type":"tool","id":"call_2","name":"edit","state":{"status":"error","input":{},"error":{"message":"denied"},"metadata":{}}},
            {"type":"reasoning","text":"done"}
        ]}, {"type":"user","id":"msg_inp_1","text":"hello"}
    ]});
    if completed_file {
        history["data"][0]["content"][2]["state"]["metadata"] =
            json!({"files":[{"file":"target.txt"}]});
    }
    history
}

/// What the host sent the editor up to one response.
struct HostRead {
    response: Value,
    updates: Vec<Value>,
    writes: Vec<Value>,
    prompts: Vec<Value>,
}

async fn read_host(
    output: &mut BufReader<tokio::process::ChildStdout>,
    input: &mut tokio::process::ChildStdin,
    id: i64,
    flood_ready: Option<&tokio::sync::Notify>,
) -> TestResult<HostRead> {
    tokio::time::timeout(std::time::Duration::from_secs(15),async {
        let mut updates = Vec::new();
        let mut writes = Vec::new();
        let mut prompts = Vec::new();
        for _ in 0..64 {
            let mut line = String::new();
            if output.read_line(&mut line).await? == 0 { return Err("ACP stdout closed".into()); }
            let row: Value = serde_json::from_str(&line)?;
            if row["id"].as_i64() == Some(id) { return Ok(HostRead { response: row, updates, writes, prompts }); }
            if row["method"] == "session/update" {
                let update = &row["params"]["update"];
                if update["sessionUpdate"] == "tool_call" && update["toolCallId"] == "call_1" {
                    if let Some(signal) = flood_ready { signal.notify_one(); }
                }
                updates.push(update.clone());
            }
            if row["method"] == "fs/write_text_file" {
                writes.push(row["params"].clone());
                write_rpc(input,json!({"jsonrpc":"2.0","id":row["id"],"result":{}})).await?;
            }
            if row["method"] == "session/request_permission" {
                prompts.push(row["params"].clone());
                write_rpc(input,json!({"jsonrpc":"2.0","id":row["id"],"result":{"outcome":{"outcome":"selected","optionId":"reject"}}})).await?;
            }
        }
        Err("ACP host frame bound exceeded".into())
    }).await.map_err(|error| format!("ACP response id={id} exceeded 15s: {error}"))?
}
