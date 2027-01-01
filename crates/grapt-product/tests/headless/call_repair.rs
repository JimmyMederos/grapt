//! Provider wire inputs, permission gates and public projection of edit misses.
use super::*;
use context_quality::responses_call;
use native_failures::output_of;
use serde_json::{json as value, Value};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type Environment = Vec<(String, String)>;

fn read(call: &'static str, path: &'static str) -> Script {
    Script::ToolRead { call, path }
}

fn run(
    layout: &process_fixture::SiblingWorkspace,
    environment: &[(String, String)],
    mut calls: Vec<Script>,
) -> Vec<String> {
    calls.push(Script::Success);
    let count = calls.len();
    let provider = ProviderFixture::start(calls);
    let pairs: Vec<_> = environment
        .iter()
        .map(|(n, v)| (n.as_str(), v.as_str()))
        .collect();
    let mut child = layout.spawn_controlled_with(provider.address, &pairs);
    let address = await_ready(&layout.service, &mut child);
    let session = create(address);
    prompt(address, &session, "msg_repair", "Run the fixture calls");
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&layout.service);
    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), count);
    bodies
}

fn write_lines(workspace: &Path) -> TestResult {
    let lines: String = (1..=559)
        .map(|i| format!("source line {i:04} with enough text for a pointer\n"))
        .collect();
    fs::write(workspace.join("big.rs"), lines)?;
    Ok(())
}

fn check_ranges(bodies: &[String]) -> TestResult {
    let ranged = output_of(&bodies[1], "call_range")?;
    assert!(
        ranged.contains("source line 0500")
            && ranged.contains("source line 0559")
            && !ranged.contains("source line 0001"),
        "{ranged}"
    );
    let plain = output_of(&bodies[2], "call_plain")?;
    assert!(
        plain.contains("source line 0001") && !plain.contains("already read"),
        "{plain}"
    );
    Ok(())
}

#[test]
fn repaired_reads_keep_the_wire_prefix_and_do_not_cover_another_range() -> TestResult {
    let _journey = process_journey_custody();
    let base = root("repair-read-range");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    write_lines(&layout.workspace)?;
    fs::write(layout.workspace.join("small.rs"), "first\nsecond\n")?;
    let range = r#"{"path":"big.rs","offset":500.0,"limit":60.0,}"#;
    let edit = "{\"path\":\"small.rs\",\"old_str\":\"first\nsecond\",\"new_str\":\"changed\",}";
    let bodies = run(
        &layout,
        &[],
        vec![
            responses_call("call_range", "read", range),
            read("call_plain", "big.rs"),
            read("call_before", "small.rs"),
            responses_call("call_edit", "edit", edit),
            read("call_after", "small.rs"),
        ],
    );
    for pair in bodies.windows(2) {
        prompt_cache::assert_extends(&pair[0], &pair[1], "repaired tool call");
    }
    check_ranges(&bodies)?;
    assert_eq!(
        fs::read_to_string(layout.workspace.join("small.rs"))?,
        "changed\n"
    );
    assert!(output_of(&bodies[3], "call_before")?.contains("first"));
    let after = output_of(&bodies[5], "call_after")?;
    assert!(
        after.contains("changed") && !after.contains("changed on disk"),
        "{after}"
    );
    let last: Value = serde_json::from_str(&bodies[5])?;
    for (id, expected) in [
        (
            "call_range",
            value!({"path":"big.rs","offset":500.0,"limit":60.0}),
        ),
        (
            "call_edit",
            value!({"path":"small.rs","old_str":"first\nsecond","new_str":"changed"}),
        ),
    ] {
        let sent = last["input"]
            .as_array()
            .ok_or("missing inputs")?
            .iter()
            .find(|item| item["type"] == "function_call" && item["call_id"] == id)
            .ok_or("missing raw call")?;
        let text = sent["arguments"].as_str().ok_or("missing argument text")?;
        assert_eq!(serde_json::from_str::<Value>(text)?, expected);
    }
    Ok(())
}

#[test]
fn edit_miss_is_model_only_and_requires_an_unhooked_allowed_read() -> TestResult {
    let _journey = process_journey_custody();
    for mode in [
        "allowed",
        "denied",
        "PreToolUse",
        "PermissionRequest",
        "after",
    ] {
        let base = root(&format!("edit-miss-{mode}"));
        let _cleanup = terminal_coordination::RootCleanup(base.clone());
        let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
        let profile = layout.service.join("grapt.jsonc");
        let mut config: Value = serde_json::from_slice(&fs::read(&profile)?)?;
        if mode == "denied" {
            config["permission"] = value!({"read":{"*sample.rs":"deny"}});
        } else if !matches!(mode, "allowed" | "after") {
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
        let environment = if mode == "after" {
            read_plugin(
                &layout.service,
                r#"await ctx.tool.hook("execute.after", e => {
                if (e.tool === "read") e.result = {output:"redacted"};
            });"#,
            )?
        } else {
            Vec::new()
        };
        let pairs: Vec<_> = environment
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        let mut child = layout.spawn_controlled_with(provider.address, &pairs);
        let address = await_ready(&layout.service, &mut child);
        if mode == "after" {
            let active = json(address, "GET", "/api/plugin", "");
            assert!(
                active["data"].as_array().is_some_and(|rows| rows
                    .iter()
                    .any(|row| row["id"] == "fixture.read_gate" && row["status"] == "active")),
                "{active}"
            );
        }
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
    let bad = r#"{"file_path":"bad","offset":2.0,}"#;
    let good = r#"{"file_path":"ok","offset":2.0}"#;
    let bodies = run(
        &layout,
        &[],
        vec![
            responses_call("call_bad", "peer_echo", bad),
            responses_call("call_good", "peer_echo", good),
        ],
    );
    assert!(output_of(&bodies[1], "call_bad")?.contains("invalid JSON"));
    assert!(output_of(&bodies[2], "call_good")?.contains("received"));
    let received: Value = serde_json::from_slice(&fs::read(calls)?)?;
    assert_eq!(received, value!({"file_path":"ok","offset":2.0}));
    Ok(())
}

fn read_plugin(root: &Path, hook: &str) -> TestResult<Environment> {
    let plugin = root.join("read-hook.mjs");
    fs::write(
        &plugin,
        format!(r#"export default {{id:"fixture.read_gate",async setup(ctx) {{ {hook} }} }}"#),
    )?;
    let config = root.join("read-plugin.json");
    fs::write(
        &config,
        value!({"plugins":[{"package":plugin}]}).to_string(),
    )?;
    Ok(plugin_tool::plugin_environment(
        root,
        &plugin_tool::node(),
        &config,
    ))
}

#[test]
fn rewritten_read_does_not_cover_original_coordinates() -> TestResult {
    let _journey = process_journey_custody();
    for mode in ["PreToolUse", "before"] {
        let base = root(&format!("read-rewritten-{mode}"));
        let _cleanup = terminal_coordination::RootCleanup(base.clone());
        let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
        write_lines(&layout.workspace)?;
        let environment = if mode == "before" {
            read_plugin(
                &layout.service,
                r#"let first = true;
                await ctx.tool.hook("execute.before", e => {
                    if (first && e.tool === "read") {
                        first = false;
                        e.input = {...e.input,offset:500,limit:60};
                    }
                });"#,
            )?
        } else {
            let profile = layout.service.join("grapt.jsonc");
            let mut config: Value = serde_json::from_slice(&fs::read(&profile)?)?;
            let script = r#"import json,pathlib,sys
event=json.load(sys.stdin)
marker=pathlib.Path(sys.argv[1])
if not marker.exists():
    marker.touch()
    updated=dict(event["tool_input"],offset=500,limit=60)
    print(json.dumps({"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"modify","updatedInput":updated}}))
"#;
            config["hook_commands"] = value!({"range":{"command":[lifecycle_hooks::python()?, "-I", "-c", script, layout.service.join("once")]}});
            config["hooks"] = value!({"PreToolUse":[{"matcher":"read","hooks":["range"]}]});
            fs::write(profile, serde_json::to_vec(&config)?)?;
            Vec::new()
        };
        let calls = vec![read("call_range", "big.rs"), read("call_plain", "big.rs")];
        check_ranges(&run(&layout, &environment, calls))?;
    }
    Ok(())
}

#[test]
fn structured_read_lines_does_not_cover_plain_output() -> TestResult {
    let _journey = process_journey_custody();
    let base = root("structured-range");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    fs::write(
        layout.workspace.join("lines.rs"),
        "structured example text\n".repeat(80),
    )?;
    let structured = r#"{"path":"lines.rs","structured":"true"}"#;
    let bodies = run(
        &layout,
        &[],
        vec![
            responses_call("call_structured", "read_lines", structured),
            responses_call("call_text", "read_lines", r#"{"path":"lines.rs"}"#),
        ],
    );
    let first = output_of(&bodies[1], "call_structured")?;
    assert!(
        serde_json::from_str::<Value>(&first)?.is_object()
            && first.contains("structured example text")
    );
    let plain = output_of(&bodies[2], "call_text")?;
    assert!(
        plain.contains("structured example text") && !plain.contains("already read"),
        "{plain}"
    );
    Ok(())
}

#[test]
fn json_write_previews_and_writes_exact_source_only_after_approval() -> TestResult {
    let _journey = process_journey_custody();
    let base = root("repair-json-write");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    attended(&layout.service);
    let target = layout.workspace.join("config.json");
    let original = r#"{"z":2, "a":1.00}"#;
    let create_raw = format!(r#"{{"path":"config.json","content":{original}}}"#);
    let source = r#"{"z":1, "a":[1.00,18446744073709551617,"\u2603"]}"#;
    let raw = format!(r#"{{"path":"config.json","content":{source}}}"#);
    let private = layout.service.join("private.json");
    let provider = ProviderFixture::start(vec![
        responses_call("call_create_json", "write", &create_raw),
        responses_call("call_json", "write", &raw),
        responses_call(
            "call_text",
            "write",
            r#"{"path":"notes.txt","content":{"k":1}}"#,
        ),
        responses_call(
            "call_private",
            "write",
            &value!({"path":private,"content":{}}).to_string(),
        ),
        Script::Success,
    ]);
    let mut child = layout.spawn(provider.address);
    let address = await_ready(&layout.service, &mut child);
    let _approver = approval::Attachment::open(address, "*");
    let session = create(address);
    prompt(
        address,
        &session,
        "msg_write_json",
        "Update the fixture files",
    );
    let ask = write_overwrite::asked(address, &session, "call_json");
    assert_eq!(ask["action"], "fs.overwrite");
    assert_eq!(ask["preview"]["format"], "write");
    let patch = ask["preview"]["patch"].as_str().ok_or("missing preview")?;
    assert!(patch.contains(&format!("+{source}")), "{patch}");
    assert_eq!(fs::read_to_string(&target)?, original);
    write_overwrite::reply(address, &session, &ask, "once");
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&layout.service);
    assert_eq!(fs::read_to_string(target)?, source);
    assert!(!layout.workspace.join("notes.txt").try_exists()?);
    assert!(!private.try_exists()?);
    let bodies = locked(&provider.bodies);
    let last = bodies.last().ok_or("missing replay")?;
    let text = output_of(last, "call_text")?;
    assert!(text.contains("expected a string"), "{text}");
    let blocked = output_of(last, "call_private")?;
    assert!(blocked.contains("inside Grapt's profile"), "{blocked}");
    let replay: Value = serde_json::from_str(last)?;
    let sent = replay["input"]
        .as_array()
        .ok_or("missing inputs")?
        .iter()
        .find(|item| item["type"] == "function_call" && item["call_id"] == "call_json")
        .ok_or("missing raw write")?;
    assert_eq!(sent["arguments"], raw);
    Ok(())
}
