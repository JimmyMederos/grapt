//! Diagnostics through provider-visible edit results and a real stdio server.
use super::*;
use serde_json::{json, Value};
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const SERVER: &str = include_str!("../fixtures/lsp_daemon.py");

fn fixture(label: &str, formatted: bool) -> TestResult<(PathBuf, PathBuf)> {
    let service = root(&format!("diagnostics-{label}-service"));
    let workspace = root(&format!("diagnostics-{label}-workspace"));
    prepare(&service, 120_000);
    unattended(&service);
    process_fixture::cleanup(&workspace);
    fs::create_dir_all(&workspace)?;
    let script = service.join("fixture.py");
    fs::write(&script, SERVER)?;
    let path = service.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&path)?)?;
    let python = if cfg!(windows) { "python" } else { "python3" };
    // These journeys witness reaping through host PIDs, which a sandbox's PID
    // namespace hides; `contained_*` journeys keep the default sandbox.
    config["sandbox"] = json!({"enabled":false});
    config["lsp"] = json!({"fixture":{
        "command":[python,script],"extensions":[".lsp"],
        "env":{"LSP_EXIT_MARKER":service.join("exits.jsonl"),
            "LSP_STARTS":service.join("starts.jsonl"),"LSP_OPENS":service.join("opens.jsonl"),
            "LSP_EVENTS":service.join("events.jsonl")}
    }});
    if formatted {
        let command = if cfg!(windows) {
            let script = service.join("formatter.cmd");
            fs::write(&script, "@echo off\r\n> \"%~1\" echo formatted\r\n")?;
            json!([std::env::var("COMSPEC")?, "/d", "/c", script, "$FILE"])
        } else {
            json!([
                "/bin/sh",
                "-c",
                "printf 'formatted\\n' > \"$1\"",
                "formatter",
                "$FILE"
            ])
        };
        config["formatter"] = json!({"fixture":{"command":command,"extensions":[".lsp"]}});
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            // Both trusted scripts use env shebangs: interpreter lookup must reject repository PATH.
            fs::write(&script, format!("#!/usr/bin/env python3\n{SERVER}"))?;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
            let fake_bin = workspace.join("fake-bin");
            fs::create_dir(&fake_bin)?;
            let fake = fake_bin.join("python3");
            fs::write(
                &fake,
                "#!/bin/sh\nprintf hijacked > \"$LSP_PATH_MARKER\"\nexit 9\n",
            )?;
            fs::set_permissions(&fake, fs::Permissions::from_mode(0o755))?;
            let inherited = std::env::var_os("PATH").ok_or("PATH absent")?;
            let search = std::env::join_paths(
                std::iter::once(fake_bin).chain(std::env::split_paths(&inherited)),
            )?;
            config["shell_environment_policy"] = json!({"set":{
                "PATH":search.to_str().ok_or("PATH encoding")?,
                "LSP_PATH_MARKER":service.join("interpreter-launched")
            }});
            config["lsp"]["fixture"]["command"] = json!([script]);
            config["formatter"]["fixture"]["command"] = json!([script, "--format", "$FILE"]);
        }
    }
    fs::write(path, serde_json::to_vec(&config)?)?;
    Ok((service, workspace))
}

fn input(call: &'static str, tool: &'static str, arguments: Value) -> Script {
    Script::ToolInput {
        call,
        tool,
        arguments,
    }
}

fn run(service: &Path, workspace: &Path, mut scripts: Vec<Script>) -> TestResult<ProviderFixture> {
    scripts.push(Script::Success);
    let provider = ProviderFixture::start(scripts);
    let mut child = process_fixture::spawn_controlled(service, provider.address);
    let address = await_ready(service, &mut child);
    let session = json(
        address,
        "POST",
        "/api/session",
        &json!({"location":{"directory":workspace}}).to_string(),
    )["data"]["id"]
        .as_str()
        .ok_or("session identity")?
        .to_owned();
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"change the source files"}"#,
    );
    permission_residuals::wait_session_idle(address, &session);
    child.stop_cleanly(service)?;
    Ok(provider)
}

fn feedback(provider: &ProviderFixture, call: &str) -> TestResult<Value> {
    let output = permission_boundaries::output(provider, call);
    assert!(!output.contains("Tool failed"), "{output}");
    let mut result: Value = serde_json::from_str(&output)?;
    assert!(result["diagnostics"].is_array(), "{output}");
    Ok(result["diagnostics"].take())
}

fn trace(service: &Path, event: &str) -> TestResult<Vec<Value>> {
    fs::read_to_string(service.join(format!("{event}.jsonl")))?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

#[test]
fn diagnostics_observe_formatted_write_edit_and_apply_patch_bytes() -> TestResult {
    let _journey = process_journey_custody();
    let (service, workspace) = fixture("formatted", true)?;
    let provider = run(
        &service,
        &workspace,
        vec![
            input(
                "write",
                "write",
                json!({"path":"notes.lsp","content":"raw\n"}),
            ),
            input(
                "edit",
                "edit",
                json!({"path":"notes.lsp","old_text":"formatted","new_text":"edited"}),
            ),
            input(
                "patch",
                "apply_patch",
                json!({"input":"*** Begin Patch\n*** Add File: patch.lsp\n+raw\n*** End Patch\n"}),
            ),
        ],
    )?;
    assert!(!service.join("interpreter-launched").try_exists()?);
    let opened = trace(&service, "opens")?;
    assert_eq!(opened.len(), 3);
    assert_eq!(trace(&service, "starts")?.len(), 1);
    assert_eq!(trace(&service, "exits")?.len(), 1);
    let mut previous = 0;
    for ((call, path), observed) in [
        ("write", "notes.lsp"),
        ("edit", "notes.lsp"),
        ("patch", "patch.lsp"),
    ]
    .into_iter()
    .zip(opened)
    {
        let output = feedback(&provider, call)?;
        let observation = &output[0];
        let text = String::from_utf8(fs::read(workspace.join(path))?)?;
        assert_eq!(text.replace("\r\n", "\n"), "formatted\n");
        assert_eq!(observation["path"], path, "{output}");
        assert_eq!(observation["server"], "fixture", "{output}");
        assert_eq!(observation["status"], "reported", "{output}");
        assert_eq!(observation["versioned"], true, "{output}");
        let version = observation["version"].as_i64().ok_or("version absent")?;
        assert!(version > previous, "{output}");
        previous = version;
        assert_eq!(observation["items"][0]["message"], text, "{output}");
        assert_eq!(observation["items"][0]["severity"], 1, "{output}");
        assert_eq!(observed["text"], text);
        assert_eq!(observed["version"], version);
    }
    process_fixture::cleanup(&service);
    process_fixture::cleanup(&workspace);
    Ok(())
}

/// A server that answered reports its version (unless unversioned) and its
/// items, or a clean document.
fn assert_observed(mode: &str, observation: &Value, output: &Value) -> TestResult {
    assert_eq!(observation["versioned"], mode != "unversioned", "{output}");
    let version = observation.get("version").ok_or("version absent")?;
    assert_eq!(version.is_null(), mode == "unversioned", "{output}");
    if mode != "unversioned" {
        assert!(version.as_i64().is_some_and(|v| v > 0));
    }
    let clean = mode == "clean";
    let status = if clean { "clean" } else { "reported" };
    assert_eq!(observation["status"], status, "{output}");
    let items = observation["items"].as_array().ok_or("items absent")?;
    assert_eq!(items.len(), usize::from(!clean));
    if !clean {
        assert_eq!(items[0]["message"], mode, "{output}");
    }
    Ok(())
}

#[test]
fn diagnostics_distinguish_current_unversioned_clean_silent_and_invalid() -> TestResult {
    let _journey = process_journey_custody();
    let (service, workspace) = fixture("modes", false)?;
    let modes = "stale unversioned clean silent invalid graceful".split_whitespace();
    let mut scripts: Vec<_> = modes
        .clone()
        .map(|mode| {
            input(
                mode,
                "write",
                json!({"path":format!("{mode}.lsp"),"content":mode}),
            )
        })
        .collect();
    let padding = "x".repeat(128 * 1024);
    for name in ["burst", "large"] {
        fs::write(
            workspace.join(format!("{name}.lsp")),
            format!("before\n{padding}\n"),
        )?;
    }
    let patch = "*** Begin Patch\n*** Update File: burst.lsp\n@@\n-before\n+burst\n*** Update File: large.lsp\n@@\n-before\n+large\n*** End Patch\n";
    scripts.push(input("burst", "apply_patch", json!({"input":patch})));
    let provider = run(&service, &workspace, scripts)?;
    let opened = trace(&service, "opens")?;
    for mode in modes.chain(["burst", "large"]) {
        let large = matches!(mode, "burst" | "large");
        let call = if large { "burst" } else { mode };
        let output = feedback(&provider, call)?;
        let entries = output.as_array().ok_or("feedback absent")?;
        assert_eq!(entries.len(), if large { 2 } else { 1 }, "{output}");
        assert!(output.to_string().len() < 64 * 1024);
        let path = format!("{mode}.lsp");
        let observation = entries
            .iter()
            .find(|e| e["path"] == path)
            .ok_or("document absent")?;
        let text = if large {
            format!("{mode}\n{padding}\n")
        } else {
            mode.into()
        };
        assert_eq!(fs::read_to_string(workspace.join(path))?, text);
        assert_eq!(observation["server"], "fixture", "{output}");
        assert!(!output.to_string().contains("must-not-surface"), "{output}");
        if matches!(mode, "silent" | "invalid") {
            assert_eq!(observation["status"], "unavailable", "{output}");
            let reason = observation["reason"].as_str().ok_or("reason absent")?;
            if mode == "invalid" {
                assert_eq!(
                    reason,
                    "LSP diagnostics exchange is incomplete: LSP diagnostic range ends before it starts"
                );
            } else {
                assert!(!reason.is_empty());
            }
            continue;
        }
        let witness = if large {
            format!("large\n{padding}\n")
        } else {
            text
        };
        assert!(opened.iter().any(|e| e["text"] == witness));
        assert_observed(mode, observation, &output)?;
    }
    assert_eq!(trace(&service, "starts")?.len(), 2);
    assert_eq!(trace(&service, "exits")?.len(), 1);
    process_fixture::cleanup(&service);
    process_fixture::cleanup(&workspace);
    Ok(())
}

#[test]
fn diagnostics_keep_the_latest_unversioned_error_after_close() -> TestResult {
    let _journey = process_journey_custody();
    let (service, workspace) = fixture("close-clear", false)?;
    let provider = run(
        &service,
        &workspace,
        vec![
            input(
                "first",
                "write",
                json!({"path":"notes.lsp","content":"unversioned-close first"}),
            ),
            input(
                "next",
                "edit",
                json!({
                    "path":"notes.lsp","old_text":"first","new_text":"error"
                }),
            ),
        ],
    )?;
    let feedback = feedback(&provider, "next")?;
    assert_eq!(feedback[0]["status"], "reported", "{feedback}");
    assert_eq!(feedback[0]["versioned"], false, "{feedback}");
    assert_eq!(
        feedback[0]["items"][0]["message"], "unversioned-close error",
        "{feedback}"
    );
    assert_eq!(trace(&service, "starts")?.len(), 1);
    process_fixture::cleanup(&service);
    process_fixture::cleanup(&workspace);
    Ok(())
}

#[test]
fn installed_servers_require_user_authority_before_edit_diagnostics() -> TestResult {
    let _journey = process_journey_custody();
    let (service, workspace) = fixture("authority", false)?;
    let bin = service.join("bin");
    fs::create_dir(&bin)?;
    let marker = service.join("server-starts");
    let script = format!(
        "import os\nwith open(os.environ['LSP_START_MARKER'], 'a') as marker: marker.write('start\\n')\n{SERVER}"
    );
    #[cfg(windows)]
    {
        fs::write(service.join("fixture.py"), &script)?;
        fs::write(
            bin.join("rust-analyzer.cmd"),
            "@echo off\r\npython \"%~dp0..\\fixture.py\"\r\n",
        )?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = bin.join("rust-analyzer");
        fs::write(&path, format!("#!/usr/bin/env python3\n{script}"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    let inherited = std::env::var_os("PATH").ok_or("PATH absent")?;
    let search =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&inherited)))?;
    let path = service.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&path)?)?;
    config
        .as_object_mut()
        .ok_or("service configuration")?
        .remove("lsp");
    config["shell_environment_policy"] = json!({"set":{
        "PATH":search.to_str().ok_or("PATH encoding")?,
        "LSP_START_MARKER":marker,
        "LSP_EXIT_MARKER":service.join("exits.jsonl"),
        "LSP_STARTS":service.join("starts.jsonl"),
        "LSP_OPENS":service.join("opens.jsonl")
    }});
    for index in 0..3 {
        let enabled = index != 0;
        if index == 1 {
            config["lsp"] = json!({"rust-analyzer":{"disabled":false}});
        } else if index == 2 {
            config["lsp"] = json!(true);
        }
        fs::write(&path, serde_json::to_vec(&config)?)?;
        let provider = run(
            &service,
            &workspace,
            vec![input(
                "authority",
                "write",
                json!({"path":"probe.rs","content":format!("source-{index}")}),
            )],
        )?;
        assert_eq!(marker.try_exists()?, enabled);
        if enabled {
            assert_eq!(
                feedback(&provider, "authority")?[0]["server"],
                "rust-analyzer"
            );
            let observed = trace(&service, "exits")?;
            assert_eq!(observed.len(), index);
            assert_eq!(observed[index - 1]["text"], format!("source-{index}"));
        } else {
            let result: Value =
                serde_json::from_str(&permission_boundaries::output(&provider, "authority"))?;
            assert!(result.get("diagnostics").is_none());
            assert_eq!(fs::read(workspace.join("probe.rs"))?, b"source-0");
        }
    }
    fs::write(
        workspace.join("grapt.json"),
        r#"{"lsp":{"rust-analyzer":{"disabled":true}}}"#,
    )?;
    let provider = run(
        &service,
        &workspace,
        vec![input(
            "restricted",
            "edit",
            json!({"path":"probe.rs","old_text":"source-2","new_text":"retained"}),
        )],
    )?;
    let result: Value =
        serde_json::from_str(&permission_boundaries::output(&provider, "restricted"))?;
    assert!(result.get("diagnostics").is_none());
    assert_eq!(fs::read(workspace.join("probe.rs"))?, b"retained");
    assert_eq!(fs::read(marker)?, b"start\nstart\n");
    process_fixture::cleanup(&service);
    process_fixture::cleanup(&workspace);
    Ok(())
}

#[test]
fn repository_lsp_command_is_refused_without_losing_the_edit() -> TestResult {
    let _journey = process_journey_custody();
    let (service, workspace) = fixture("project", false)?;
    fs::write(
        workspace.join("grapt.json"),
        r#"{"lsp":{"untrusted":{"command":["must-not-launch"],"extensions":[".lsp"]}}}"#,
    )?;
    let provider = run(
        &service,
        &workspace,
        vec![input(
            "project",
            "write",
            json!({"path":"notes.lsp","content":"retained"}),
        )],
    )?;
    assert_eq!(fs::read(workspace.join("notes.lsp"))?, b"retained");
    let output = feedback(&provider, "project")?;
    assert_eq!(output[0]["status"], "unavailable", "{output}");
    let reason = output[0]["reason"].as_str().ok_or("reason absent")?;
    assert!(reason.contains("project lsp configuration"), "{output}");
    process_fixture::cleanup(&service);
    process_fixture::cleanup(&workspace);
    Ok(())
}

#[test]
fn navigation_shares_the_edit_server_restarts_after_crash_and_reaps_at_shutdown() -> TestResult {
    let _journey = process_journey_custody();
    let (service, workspace) = fixture("navigation", false)?;
    let query = |call, operation| {
        let mut args = json!({"path":"source.lsp","operation":operation});
        if operation != "symbols" {
            args["line"] = 0.into();
            args["character"] = 0.into();
        }
        input(call, "lsp", args)
    };
    let provider = run(
        &service,
        &workspace,
        vec![
            input(
                "write",
                "write",
                json!({"path":"source.lsp","content":"original"}),
            ),
            query("definition", "definition"),
            query("references", "references"),
            query("hover", "hover"),
            query("symbols", "symbols"),
            input(
                "crash",
                "write",
                json!({"path":"crash.lsp","content":"crash"}),
            ),
            query("again", "hover"),
        ],
    )?;
    assert_eq!(feedback(&provider, "write")?[0]["status"], "reported");
    assert_eq!(feedback(&provider, "crash")?[0]["status"], "unavailable");
    let output = |call| -> TestResult<Value> {
        Ok(serde_json::from_str(&permission_boundaries::output(
            &provider, call,
        ))?)
    };
    let definition = output("definition")?;
    assert!(
        definition["result"]["uri"]
            .as_str()
            .is_some_and(|uri| uri.ends_with("/source.lsp")),
        "{definition}"
    );
    let refs = output("references")?;
    assert_eq!(refs["omittedLocations"], 1, "{refs}");
    assert_eq!(refs["result"][0], definition["result"]);
    assert_eq!(output("hover")?["result"]["contents"]["value"], "original");
    assert_eq!(output("symbols")?["result"][0]["name"], "probe");
    assert_eq!(output("again")?["result"]["contents"]["value"], "original");
    let starts = trace(&service, "starts")?;
    let opens = trace(&service, "opens")?;
    let exits = trace(&service, "exits")?;
    assert_eq!(starts.len(), 2);
    assert_eq!(opens.len(), 7);
    assert_eq!(exits.len(), 1);
    for open in &opens[..6] {
        assert_eq!(open["pid"], starts[0]["pid"]);
    }
    assert_ne!(starts[0]["pid"], starts[1]["pid"]);
    assert_eq!(opens[6]["pid"], starts[1]["pid"]);
    assert_eq!(exits[0]["pid"], starts[1]["pid"]);
    #[cfg(target_os = "linux")]
    for start in starts {
        let pid = start["pid"].as_u64().ok_or("server PID absent")?;
        assert!(
            !Path::new("/proc").join(pid.to_string()).exists(),
            "daemon {pid} survived service shutdown"
        );
    }
    process_fixture::cleanup(&service);
    process_fixture::cleanup(&workspace);
    Ok(())
}

#[test]
fn navigation_reuses_the_daemon_after_progress_timeout_and_rpc_error() -> TestResult {
    let _journey = process_journey_custody();
    let (service, workspace) = fixture("recoverable", false)?;
    let files = ["idle-flood", "wait-for-cancel", "rpc-error", "ready"];
    for name in files {
        fs::write(workspace.join(format!("{name}.lsp")), name)?;
    }
    let query = |call, file| {
        input(
            call,
            "lsp",
            json!({
                "path":format!("{file}.lsp"), "operation":"hover", "line":0, "character":0
            }),
        )
    };
    let provider = run(
        &service,
        &workspace,
        vec![
            query("flood", "idle-flood"),
            query("after-flood", "ready"),
            query("timeout", "wait-for-cancel"),
            query("after-timeout", "ready"),
            query("rpc-error", "rpc-error"),
            query("after-error", "ready"),
        ],
    )?;
    let output = |call| permission_boundaries::output(&provider, call);
    for (call, expected) in [
        ("flood", "idle-flood"),
        ("after-flood", "ready"),
        ("after-timeout", "ready"),
        ("after-error", "ready"),
    ] {
        let result: Value = serde_json::from_str(&output(call))?;
        assert_eq!(result["result"]["contents"]["value"], expected, "{result}");
    }
    assert!(output("timeout").contains("timed out"));
    assert!(output("rpc-error").contains("-32601"));
    let starts = trace(&service, "starts")?;
    let opens = trace(&service, "opens")?;
    let events = trace(&service, "events")?;
    assert_eq!(starts.len(), 1);
    assert_eq!(opens.len(), 6);
    assert!(opens.iter().all(|open| open["pid"] == starts[0]["pid"]));
    assert_eq!(events[0]["event"], "flood");
    assert_eq!(events[0]["frames"], 1024);
    assert_eq!(events[1]["event"], "waiting");
    assert_eq!(events[2]["event"], "cancel");
    assert_eq!(events[1]["id"], events[2]["id"]);
    assert_eq!(trace(&service, "exits")?.len(), 1);
    process_fixture::cleanup(&service);
    process_fixture::cleanup(&workspace);
    Ok(())
}

#[cfg(target_os = "linux")]
fn file_uri(path: &Path) -> TestResult<String> {
    Ok(url::Url::from_file_path(path)
        .map_err(|()| "file URI")?
        .to_string())
}

/// The server indexes repository code with the user's own sandbox: it cannot
/// read the profile or write outside the workspace, and neither diagnostics
/// nor hover hand the agent a link to a file outside it.
#[cfg(target_os = "linux")]
#[test]
fn contained_server_reaches_only_the_workspace_and_its_replies_stay_inside() -> TestResult {
    let _journey = process_journey_custody();
    let (service, workspace) = fixture("contained", false)?;
    let tools = root("diagnostics-contained-tools");
    let outside = root("diagnostics-contained-outside");
    for directory in [&tools, &outside] {
        process_fixture::cleanup(directory);
        fs::create_dir_all(directory)?;
    }
    // The profile is the sandbox's private path; its secret must stay there.
    let secret = service.join("secret.env");
    fs::write(&secret, "TOKEN=contained-secret")?;
    let escaped = outside.join("escaped");
    let script = tools.join("fixture.py");
    fs::write(&script, SERVER)?;
    let path = service.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&path)?)?;
    config["sandbox"] = json!({"enabled":true,"writable_roots":[tools]});
    config["lsp"]["fixture"]["command"] = json!(["python3", script]);
    config["lsp"]["fixture"]["env"] = json!({
        "LSP_STARTS":tools.join("starts.jsonl"),"LSP_OPENS":tools.join("opens.jsonl"),
        "LSP_EXIT_MARKER":tools.join("exits.jsonl"),
        "LSP_PROBE_READ":secret,"LSP_PROBE_WRITE":escaped
    });
    fs::write(&path, serde_json::to_vec(&config)?)?;
    let leak = format!("see {}", file_uri(&secret)?);
    std::os::unix::fs::symlink(&secret, workspace.join("linked.lsp"))?;
    let hover = |call, file: &str| {
        input(
            call,
            "lsp",
            json!({"path":file,"operation":"hover","line":0,"character":0}),
        )
    };
    let provider = run(
        &service,
        &workspace,
        vec![
            input(
                "probe",
                "write",
                json!({"path":"probe.lsp","content":"probe"}),
            ),
            input("leak", "write", json!({"path":"leak.lsp","content":leak})),
            hover("hover", "leak.lsp"),
            hover("linked", "linked.lsp"),
        ],
    )?;
    let probe = feedback(&provider, "probe")?;
    assert_eq!(probe[0]["status"], "reported", "{probe}");
    // Each probe reports its error's type: the read and the write both fail.
    let outcomes = probe[0]["items"][0]["message"]
        .as_str()
        .ok_or("probe outcome absent")?;
    assert!(
        outcomes
            .split(' ')
            .all(|outcome| outcome.ends_with("Error")),
        "{probe}"
    );
    assert!(
        !escaped.try_exists()?,
        "the server wrote outside the workspace"
    );
    let leaked = feedback(&provider, "leak")?;
    assert_eq!(
        leaked[0]["items"][0]["message"], "see <outside workspace>",
        "{leaked}"
    );
    assert_eq!(leaked[0]["omittedLocations"], 1, "{leaked}");
    let hovered: Value = serde_json::from_str(&permission_boundaries::output(&provider, "hover"))?;
    assert_eq!(
        hovered["result"]["contents"]["value"], "see <outside workspace>",
        "{hovered}"
    );
    assert_eq!(hovered["omittedLocations"], 1, "{hovered}");
    let linked = permission_boundaries::output(&provider, "linked");
    assert!(linked.contains("outside the project root"), "{linked}");
    // The model wrote the secret's path itself; its contents never reach it.
    let bodies = locked(&provider.bodies).join("\n");
    assert!(!bodies.contains("contained-secret"));
    assert_eq!(trace(&tools, "starts")?.len(), 1);
    for directory in [&service, &workspace, &tools, &outside] {
        process_fixture::cleanup(directory);
    }
    Ok(())
}

/// Nobody answers a prompt after an edit, so a policy that only asks for
/// `lsp` keeps the edit and starts no server.
#[test]
fn edit_diagnostics_start_no_server_the_policy_only_asks_for() -> TestResult {
    let _journey = process_journey_custody();
    let (service, workspace) = fixture("consent", false)?;
    let user = service.join("global-config").join("grapt.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&user)?)?;
    config["permission"]["lsp"] = json!("ask");
    fs::write(&user, serde_json::to_vec(&config)?)?;
    let provider = run(
        &service,
        &workspace,
        vec![input(
            "consent",
            "write",
            json!({"path":"notes.lsp","content":"unapproved"}),
        )],
    )?;
    assert_eq!(fs::read(workspace.join("notes.lsp"))?, b"unapproved");
    let output = feedback(&provider, "consent")?;
    assert_eq!(output[0]["status"], "unavailable", "{output}");
    let reason = output[0]["reason"].as_str().ok_or("reason absent")?;
    assert!(reason.contains("none was approved to start"), "{output}");
    assert!(
        !service.join("starts.jsonl").try_exists()?,
        "a server started"
    );
    process_fixture::cleanup(&service);
    process_fixture::cleanup(&workspace);
    Ok(())
}
