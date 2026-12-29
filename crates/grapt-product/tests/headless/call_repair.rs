//! Provider wire inputs, permission gates and public projection of edit misses.
use super::*;
use context_quality::responses_call;
use native_failures::output_of;
use serde_json::{json as value, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn repaired_reads_keep_the_wire_prefix_and_do_not_cover_another_range() -> TestResult {
    let _journey = process_journey_custody();
    let base = root("repair-read-range");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    let lines: String = (1..=559)
        .map(|i| format!("source line {i:04} with enough text for a pointer\n"))
        .collect();
    fs::write(layout.workspace.join("big.rs"), lines)?;
    fs::write(layout.workspace.join("small.rs"), "first\nsecond\n")?;
    let range = r#"{"path":"big.rs","offset":500.0,"limit":60.0,}"#;
    let edit = "{\"path\":\"small.rs\",\"old_str\":\"first\nsecond\",\"new_str\":\"changed\",}";
    let provider = ProviderFixture::start(vec![
        responses_call("call_range", "read", range),
        Script::ToolRead {
            call: "call_plain",
            path: "big.rs",
        },
        responses_call("call_edit", "edit", edit),
        Script::Success,
    ]);
    let mut child = layout.spawn(provider.address);
    let address = await_ready(&layout.service, &mut child);
    let session = create(address);
    prompt(
        address,
        &session,
        "msg_repair_range",
        "Read both windows and update small.rs",
    );
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&layout.service);
    let bodies = locked(&provider.bodies);
    assert_eq!(bodies.len(), 4);
    for pair in bodies.windows(2) {
        prompt_cache::assert_extends(&pair[0], &pair[1], "repaired tool call");
    }
    let ranged = output_of(&bodies[1], "call_range")?;
    assert!(
        ranged.contains("source line 0500") && ranged.contains("source line 0559"),
        "{ranged}"
    );
    let plain = output_of(&bodies[2], "call_plain")?;
    assert!(
        plain.contains("source line 0001") && !plain.contains("Unchanged file"),
        "{plain}"
    );
    assert_eq!(
        fs::read_to_string(layout.workspace.join("small.rs"))?,
        "changed\n"
    );
    let last: Value = serde_json::from_str(&bodies[3])?;
    for (id, raw) in [("call_range", range), ("call_edit", edit)] {
        let sent = last["input"]
            .as_array()
            .ok_or("missing inputs")?
            .iter()
            .find(|item| item["type"] == "function_call" && item["call_id"] == id)
            .ok_or("missing raw call")?;
        assert_eq!(sent["arguments"], raw);
    }
    Ok(())
}

#[test]
fn edit_miss_is_model_only_and_requires_an_unhooked_allowed_read() -> TestResult {
    let _journey = process_journey_custody();
    for mode in ["allowed", "denied", "PreToolUse", "PermissionRequest"] {
        let base = root(&format!("edit-miss-{mode}"));
        let _cleanup = terminal_coordination::RootCleanup(base.clone());
        let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
        let profile = layout.service.join("grapt.jsonc");
        let mut config: Value = serde_json::from_slice(&fs::read(&profile)?)?;
        if mode == "denied" {
            config["permission"] = value!({"read":{"*sample.rs":"deny"}});
        } else if mode != "allowed" {
            config["hook_commands"] = value!({"deny_read":{"command":[lifecycle_hooks::python()?, "-I", "-c", "import sys; sys.exit(2)"]}});
            config["hooks"] = value!({(mode):[{"matcher":"read","hooks":["deny_read"]}]});
        }
        fs::write(profile, serde_json::to_vec(&config)?)?;
        let line = format!("MODEL_ONLY_{}", "x".repeat(184));
        let text = format!("anchor\n{}", format!("{line}\n").repeat(11));
        fs::write(layout.workspace.join("sample.rs"), &text)?;
        let provider = ProviderFixture::start(vec![
            Script::ToolInput {
                call: "call_miss",
                tool: "edit",
                arguments: value!({"path":"sample.rs","old_text":format!("anchor\n{}", "old\n".repeat(11)),"new_text":"changed"}),
            },
            Script::Success,
        ]);
        let mut child = layout.spawn(provider.address);
        let address = await_ready(&layout.service, &mut child);
        let session = create(address);
        prompt(address, &session, "msg_edit_miss", "Update sample.rs");
        permission_residuals::wait_session_idle(address, &session);
        let bodies = locked(&provider.bodies);
        assert_eq!(bodies.len(), 2, "{mode}");
        let output = output_of(&bodies[1], "call_miss")?;
        assert!(output.contains("reread the file"), "{mode}: {output}");
        assert_eq!(
            output.contains("nearest text"),
            mode == "allowed",
            "{mode}: {output}"
        );
        assert_eq!(output.contains("MODEL_ONLY_"), mode == "allowed");
        if mode == "allowed" {
            assert!(output.len() > 2048 && output.len() < 3000);
        }
        let history = json(
            address,
            "GET",
            &format!("/api/session/{session}/message?order=asc"),
            "",
        );
        let error = history["data"]
            .as_array()
            .ok_or("missing history")?
            .iter()
            .filter_map(|message| message["content"].as_array())
            .flatten()
            .find(|part| part["id"] == "call_miss")
            .ok_or("missing edit")?["state"]["error"]["message"]
            .as_str()
            .ok_or("missing public error")?;
        assert!(
            error.contains("reread the file")
                && !error.contains("MODEL_ONLY_")
                && !error.contains("nearest text"),
            "{mode}: {error}"
        );
        child.stop_after_witness(&layout.service);
    }
    Ok(())
}

#[test]
fn published_mcp_arguments_are_never_repaired() -> TestResult {
    let _journey = process_journey_custody();
    let base = root("unrepaired-mcp");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    let server = r#"
import json,sys
def send(i,result): print(json.dumps(dict(jsonrpc='2.0',id=i,result=result)),flush=True)
for _ in range(64):
    line=sys.stdin.readline(1048577)
    if not line: break
    v=json.loads(line); method=v.get('method'); i=v.get('id')
    if method=='initialize':
        send(i,dict(protocolVersion='2025-06-18',serverInfo=dict(name='peer',version='1'),capabilities=dict(tools={})))
    elif method=='tools/list':
        send(i,dict(tools=[dict(name='echo',description='Echo',inputSchema=dict(type='object'))]))
    elif method=='tools/call':
        with open(sys.argv[1],'a') as record: record.write(json.dumps(v['params']['arguments'])+'\n')
        send(i,dict(content=[dict(type='text',text='received')]))
"#;
    let calls = layout.service.join("calls.jsonl");
    let global = layout.service.join("global-config");
    fs::create_dir_all(&global)?;
    fs::write(global.join("grapt.json"), value!({
        "permission":{"peer_echo":"allow"},
        "mcp":{"peer":{"type":"local","codemode":false,"command":[lifecycle_hooks::python()?, "-I", "-c", server, calls]}}
    }).to_string())?;
    let provider = ProviderFixture::start(vec![
        responses_call(
            "call_bad",
            "peer_echo",
            r#"{"file_path":"bad","offset":2.0,}"#,
        ),
        responses_call(
            "call_good",
            "peer_echo",
            r#"{"file_path":"ok","offset":2.0}"#,
        ),
        Script::Success,
    ]);
    let mut child = layout.spawn(provider.address);
    let address = await_ready(&layout.service, &mut child);
    let session = create(address);
    prompt(address, &session, "msg_mcp_raw", "Echo both inputs");
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&layout.service);
    let bodies = locked(&provider.bodies);
    assert_eq!(bodies.len(), 3);
    assert!(output_of(&bodies[1], "call_bad")?.contains("invalid JSON"));
    assert!(output_of(&bodies[2], "call_good")?.contains("received"));
    let received: Value = serde_json::from_slice(&fs::read(calls)?)?;
    assert_eq!(received, value!({"file_path":"ok","offset":2.0}));
    Ok(())
}
