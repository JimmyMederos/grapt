//! A real PTY runs through production permissions, tool capture and continuation.
use super::*;

#[cfg(target_os = "linux")]
const CONTAINED_INTERRUPT_PROBE: &str = r#"set -e
for path in ../service/database.sqlite3 ../service/credential-fixture ../account-fixture/.aws/credentials \
    ../account-fixture/.netrc ../account-fixture/.git-credentials ../account-fixture/.cargo/credentials.toml \
    ../account-fixture/.config/gh/hosts.yml; do
    if cat "$path" >/dev/null 2>&1; then exit 90; fi
done
if test -d ../account-fixture/.npmrc || test -e ../account-fixture/.docker; then exit 92; fi
test -r CLAUDE.md
if (printf changed > CLAUDE.md) 2>/dev/null; then exit 91; fi
git diff --no-index -- CLAUDE.md workspace.txt > workspace.diff || test "$?" = 1
grep -Fxq '+workspace fixture' workspace.diff
python3 -c 'import errno, socket
for flags in (0, socket.SOCK_CLOEXEC | socket.SOCK_NONBLOCK):
    try:
        socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM | flags)
    except OSError as error:
        assert error.errno == errno.EPERM, error
    else:
        raise AssertionError("datagram socket pair admitted")
left, right = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
left.close()
right.close()'
printf POLICY_CHECKS_PASSED
trap 'printf SIGINT_CAUGHT; exit 23' INT; printf READY; sleep 60"#;

/// Fake host credential stores the contained probe must not read.
#[cfg(target_os = "linux")]
fn plant_host_credentials(home: &Path) -> std::io::Result<()> {
    fs::create_dir(home.join(".aws"))?;
    fs::write(home.join(".aws/credentials"), "fake cloud credentials\n")?;
    fs::write(
        home.join(".netrc"),
        "machine example.invalid password fake\n",
    )?;
    fs::write(
        home.join(".git-credentials"),
        "https://fake:fake@example.invalid\n",
    )?;
    fs::create_dir(home.join(".cargo"))?;
    fs::write(
        home.join(".cargo/credentials.toml"),
        "[registry]\ntoken = \"fake\"\n",
    )?;
    fs::create_dir_all(home.join(".config/gh"))?;
    fs::write(
        home.join(".config/gh/hosts.yml"),
        "example.invalid:\n  oauth_token: fake\n",
    )
}

/// While a contained command runs under a writable home, an absent file
/// store is held by a file, never a directory, and the absent `.docker`
/// directory around one is not created on the host.
#[cfg(target_os = "linux")]
fn assert_absent_credential_stores_keep_their_shape(home: &Path) {
    assert!(!home.join(".npmrc").is_dir(), "host .npmrc is a directory");
    assert!(
        !home.join(".docker").exists(),
        "host .docker was created for an absent store"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn contained_ctrl_c_preserves_the_command_handler_and_exit_status(
) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let _journey = process_journey_custody();
    for tty in [false, true] {
        let base = root(if tty {
            "sandbox-ctrl-c-pty"
        } else {
            "sandbox-ctrl-c-pipes"
        });
        let root = base.join("service");
        prepare(&root, 200_000);
        let install = base.join("install");
        let home = base.join("account-fixture");
        let config = base.join("global-config");
        let workspace = base.join("workspace");
        for directory in [&install, &home, &config, &workspace] {
            fs::create_dir(directory)?;
        }
        plant_host_credentials(&home)?;
        fs::write(workspace.join("CLAUDE.md"), "fixture instruction\n")?;
        fs::write(workspace.join("workspace.txt"), "workspace fixture\n")?;
        assert!(root.join("database.sqlite3").is_file());
        let binary = install.join("grapt-server");
        fs::copy(shipped_cli::product_binary(), &binary)?;
        let credential = root.join("credential-fixture");
        fs::write(&credential, "fake service credential\n")?;
        fs::set_permissions(credential, fs::Permissions::from_mode(0o600))?;
        fs::write(
            config.join("grapt.json"),
            serde_json::to_vec(&serde_json::json!({
                "sandbox":{"enabled":true,"network":false,"writable_roots":[base]}
            }))?,
        )?;
        unattended(&base);
        let provider = ProviderFixture::start(vec![
            Script::ToolInput {
                call: "call_contained_start",
                tool: "exec_command",
                arguments: serde_json::json!({"cmd": CONTAINED_INTERRUPT_PROBE,
                    "tty":tty,"yield_time_ms":1000,"timeout_ms":10_000}),
            },
            Script::Success,
            Script::TerminalInput {
                call: "call_contained_interrupt",
                source_call: "call_contained_start",
                chars: "\u{3}",
            },
            Script::Success,
        ]);
        let mut command = grapt_service::launcher_environment::command(binary);
        command
            .args(["serve", "--service"])
            .arg(&root)
            .args(["--port", "0"])
            .env("GRAPT_TEST_CATALOG_ROOT", &base)
            .env("GRAPT_TEST_HOME", &home)
            .env("GRAPT_CONFIG_DIR", &config)
            .env(
                "GRAPT_LIVE_HEADLESS_LOOPBACK",
                format!("http://{}", provider.address),
            );
        grapt_service::launcher_environment::scrub(&mut command);
        let mut child = process_fixture::spawn_captured(&root, &mut command);
        let address = await_ready(&root, &mut child);
        let session = json(
            address,
            "POST",
            "/api/session",
            &serde_json::json!({"location":{"directory":workspace}}).to_string(),
        )["data"]["id"]
            .as_str()
            .ok_or("Session identity absent")?
            .to_owned();
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            r#"{"text":"Run and interrupt the contained command"}"#,
        );
        wait_calls(&provider.calls, 2);
        permission_residuals::wait_session_idle(address, &session);
        assert_contained_command_started(&provider)?;
        assert_absent_credential_stores_keep_their_shape(&home);
        assert_contained_command_interrupt_result(&provider, address, session)?;
        assert_eq!(
            fs::read_to_string(workspace.join("CLAUDE.md"))?,
            "fixture instruction\n"
        );
        child.stop_after_witness(&root);
        drop(child);
        process_fixture::cleanup(&base);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn assert_contained_command_started(
    provider: &ProviderFixture,
) -> Result<(), Box<dyn std::error::Error>> {
    let initial = provider_tool_output(provider, "call_contained_start")?;
    assert!(
        initial["ran"] == true
            && initial["enforcement"]["kind"] == "platform_sandbox"
            && initial["enforcement"]["backend"] == "bwrap",
        "Contained command refused before interruption: {initial}"
    );
    assert!(
        initial["output"]
            .as_str()
            .is_some_and(|output| output.contains("POLICY_CHECKS_PASSED")),
        "{initial}"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn assert_contained_command_interrupt_result(
    provider: &ProviderFixture,
    address: SocketAddr,
    session: String,
) -> Result<(), Box<dyn std::error::Error>> {
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"Interrupt the same contained command"}"#,
    );
    wait_calls(&provider.calls, 4);
    permission_residuals::wait_session_idle(address, &session);
    let outcome = provider_tool_output(provider, "call_contained_interrupt")?;
    assert_eq!(outcome["exit_code"], 23, "{outcome}");
    assert!(
        outcome["output"]
            .as_str()
            .is_some_and(|text| text.contains("SIGINT_CAUGHT")),
        "{outcome}"
    );
    assert_eq!(outcome["enforcement"]["backend"], "bwrap", "{outcome}");
    assert_eq!(outcome["cleanup"], "complete", "{outcome}");
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn exact_write_consent_retries_inside_containment_and_revokes_each_scope(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    for (reply, scope) in [
        ("once", "run"),
        ("session", "session"),
        ("always", "project"),
    ] {
        let base = root(&format!("sandbox-grant-{reply}"));
        let service = base.join("service");
        prepare(&service, 200_000);
        let install = base.join("install");
        let home = base.join("home");
        let config = base.join("config");
        let workspace = base.join("workspace");
        let temporary = base.join("temporary");
        for path in [&install, &home, &config, &workspace, &temporary] {
            fs::create_dir(path)?;
        }
        let git_config = reserve_git_config_probe(&workspace, reply == "session")?;
        let target = base.join("approved[*]-file");
        let sibling = base.join("approved[probe]-file");
        fs::write(&target, "original")?;
        fs::write(&sibling, "sibling-original")?;
        fs::write(
            config.join("grapt.json"),
            br#"{"sandbox":{"enabled":true,"network":false}}"#,
        )?;
        let mut settings = fs::read_to_string(service.join("service.conf"))?;
        settings.push_str("permission_preset=bypass\n");
        fs::write(service.join("service.conf"), settings)?;
        let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
        let provider = ProviderFixture::start(vec![
            Script::ToolInput {
                call: "call_withdrawn_ask",
                tool: "request_sandbox_access",
                arguments: serde_json::json!({"path":target,"cmd":format!("printf UNAPPROVED > {}", quote(&target))}),
            },
            Script::Success,
            Script::ToolInput {
                call: "call_exact_retry",
                tool: "request_sandbox_access",
                arguments: serde_json::json!({"path":target,"host":null,"cmd":format!("printf ALLOWED > {}; if printf ESCAPE > {}; then exit 91; fi; printf NARROW_RETRY_READY; sleep 60", quote(&target), quote(&sibling)),"yield_time_ms":250,"timeout_ms":60_000}),
            },
            Script::Success,
            Script::TerminalInput {
                call: "call_revoked_poll",
                source_call: "call_exact_retry",
                chars: "",
            },
            Script::Success,
        ]);
        let binary = install.join("grapt-server");
        fs::copy(shipped_cli::product_binary(), &binary)?;
        let mut command = grapt_service::launcher_environment::command(binary);
        command
            .args(["serve", "--service"])
            .arg(&service)
            .args(["--port", "0"])
            .env("GRAPT_TEST_CATALOG_ROOT", &base)
            .env("GRAPT_TEST_HOME", &home)
            .env("GRAPT_CONFIG_DIR", &config)
            .env("TMPDIR", &temporary)
            .env(
                "GRAPT_LIVE_HEADLESS_LOOPBACK",
                format!("http://{}", provider.address),
            );
        grapt_service::launcher_environment::scrub(&mut command);
        let mut child = process_fixture::spawn_captured(&service, &mut command);
        let address = await_ready(&service, &mut child);
        let session = json(
            address,
            "POST",
            "/api/session",
            &serde_json::json!({"location":{"directory":workspace}}).to_string(),
        )["data"]["id"]
            .as_str()
            .ok_or("Session identity absent")?
            .to_owned();
        let _approver = approval::Attachment::open(address, &session);
        let list_path = withdraw_unanswered_sandbox_grant(&target, &provider, address, &session)?;
        let grant = grant_exact_sandbox_write(
            (reply, scope),
            &target,
            &sibling,
            &provider,
            address,
            &session,
            &list_path,
        )?;
        assert_revoked_sandbox_grant_denies_write(
            sibling, &provider, address, session, list_path, &grant,
        )?;
        child.stop_after_witness(&service);
        drop(child);
        assert!(
            !git_config.try_exists()?,
            "sandbox retry created Git config"
        );
        process_fixture::cleanup(&base);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn reserve_git_config_probe(
    workspace: &Path,
    start_without_config: bool,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let git_config = workspace.join(".git/config");
    if start_without_config {
        let status = Command::new("git")
            .args(["init", "--quiet"])
            .arg(workspace)
            .status()?;
        assert!(status.success(), "Git fixture was not initialized");
        fs::remove_file(&git_config)?;
    }
    Ok(git_config)
}

#[cfg(target_os = "linux")]
fn next_sandbox_ask(address: SocketAddr, session: &str) -> Result<serde_json::Value, String> {
    let mut ask = None;
    let observed = permission_residuals::wait_until(
        Duration::from_secs(20),
        Duration::from_millis(20),
        || {
            let listed = json(
                address,
                "GET",
                &format!("/api/session/{session}/permission"),
                "",
            );
            ask = listed["data"]
                .as_array()
                .and_then(|rows| rows.first())
                .cloned();
            ask.is_some()
        },
    );
    if observed.is_none() {
        return Err(
            "A generic bypass silently expanded containment or the grant ask was lost".into(),
        );
    }
    ask.ok_or_else(|| "Sandbox consent request absent".into())
}

#[cfg(target_os = "linux")]
fn withdraw_unanswered_sandbox_grant(
    target: &Path,
    provider: &ProviderFixture,
    address: SocketAddr,
    session: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"Request access, then withdraw it while approval is pending"}"#,
    );
    let old = next_sandbox_ask(address, session)?;
    let list_path = format!("/api/session/{session}/sandbox-grants");
    let withdrawn = json(
        address,
        "POST",
        &format!("{list_path}/revoke"),
        &serde_json::json!({"scope":"session","resource":target}).to_string(),
    );
    assert_eq!(withdrawn["state"], "complete", "{withdrawn}");
    wait_calls(&provider.calls, 2);
    permission_residuals::wait_session_idle(address, session);
    let permission = old["id"].as_str().ok_or("Old permission identity absent")?;
    let (late_status, _) = request(
        address,
        "POST",
        &format!("/api/session/{session}/permission/{permission}/reply"),
        r#"{"reply":"always"}"#,
    );
    assert_eq!(
        late_status, 409,
        "A withdrawn pending ask must refuse a conflicting late approval"
    );
    assert_eq!(fs::read_to_string(target)?, "original");
    Ok(list_path)
}

#[cfg(target_os = "linux")]
fn grant_exact_sandbox_write(
    decision: (&str, &str),
    target: &Path,
    sibling: &Path,
    provider: &ProviderFixture,
    address: SocketAddr,
    session: &str,
    list_path: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let (reply, scope) = decision;
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"Request fresh consent for the exact contained retry"}"#,
    );
    let ask = next_sandbox_ask(address, session)?;
    assert_eq!(
        fs::read_to_string(target)?,
        "original",
        "Effect ran before consent"
    );
    assert_eq!(
        ask["save"],
        serde_json::json!([target]),
        "Remembered consent widened beyond the target"
    );
    let permission = ask["id"].as_str().ok_or("Permission identity absent")?;
    let (status, _) = request(
        address,
        "POST",
        &format!("/api/session/{session}/permission/{permission}/reply"),
        &serde_json::json!({"reply":reply}).to_string(),
    );
    assert_eq!(status, 204);
    wait_calls(&provider.calls, 4);
    permission_residuals::wait_session_idle(address, session);
    let retry = provider_tool_output(provider, "call_exact_retry")?;
    assert_eq!(fs::read_to_string(target)?, "ALLOWED", "{retry}");
    assert_eq!(fs::read_to_string(sibling)?, "sibling-original");
    let inventory = json(address, "GET", list_path, "");
    let grant = inventory["data"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["scope"] == scope))
        .ok_or("Grant scope absent")?;
    assert_eq!(grant["resource"], target.to_string_lossy().as_ref());
    Ok(grant.clone())
}

fn provider_tool_text(
    provider: &ProviderFixture,
    call_id: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let bodies = locked(&provider.bodies);
    let continued: serde_json::Value =
        serde_json::from_str(bodies.last().ok_or("Tool continuation absent")?)?;
    continued["input"]
        .as_array()
        .ok_or("Tool continuation input absent")?
        .iter()
        .find(|row| row["type"] == "function_call_output" && row["call_id"] == call_id)
        .and_then(|row| row["output"].as_str())
        .map(str::to_owned)
        .ok_or_else(|| format!("Tool continuation output absent for {call_id}").into())
}

fn provider_tool_output(
    provider: &ProviderFixture,
    call_id: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let output = provider_tool_text(provider, call_id)?;
    serde_json::from_str(&output)
        .map_err(|error| format!("tool output was not JSON ({error}): {output}").into())
}

#[cfg(target_os = "linux")]
fn assert_revoked_sandbox_grant_denies_write(
    sibling: PathBuf,
    provider: &ProviderFixture,
    address: SocketAddr,
    session: String,
    list_path: String,
    grant: &serde_json::Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let revoked = json(
        address,
        "POST",
        &format!("{list_path}/revoke"),
        &grant.to_string(),
    );
    assert_eq!(revoked["state"], "complete", "{revoked}");
    assert!(json(address, "GET", &list_path, "")["data"]
        .as_array()
        .is_some_and(Vec::is_empty));
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"Poll the existing command after revocation"}"#,
    );
    wait_calls(&provider.calls, 6);
    permission_residuals::wait_session_idle(address, &session);
    let output = provider_tool_output(provider, "call_revoked_poll")?;
    assert_eq!(output["status"], "cancelled", "{output}");
    assert_eq!(output["cleanup"], "complete", "{output}");
    assert_eq!(output["enforcement"]["backend"], "bwrap", "{output}");
    assert_eq!(fs::read_to_string(&sibling)?, "sibling-original");
    Ok(())
}

#[test]
fn pty_input_output_and_restart_refusal_cross_the_production_tool_path(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let base = root("terminal-io");
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 200_000);
    let root = layout.service.as_path();
    unattended(root);
    #[cfg(windows)]
    let command = "set /p reply=ready^> & set reply";
    #[cfg(not(windows))]
    let command = "test -t 0 && test -t 1 || exit 17; printf 'ready> '; IFS= read -r word; printf '\\nreply=%s\\n' \"$word\"";
    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "call_terminal_start",
            tool: "exec_command",
            arguments: serde_json::json!({"cmd":command,"tty":true,"yield_time_ms":250,"timeout_ms":30_000}),
        },
        Script::TerminalInput {
            call: "call_terminal_input",
            source_call: "call_terminal_start",
            chars: "seat\n",
        },
        Script::Success,
        Script::TerminalInput {
            call: "call_terminal_reopen",
            source_call: "call_terminal_start",
            chars: "",
        },
        Script::Success,
    ]);
    let mut child = layout.spawn(provider.address);
    let address = await_ready(root, &mut child);
    let session = create(address);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"run the interactive command"}"#,
    );
    permission_residuals::wait_session_idle(address, &session);
    let result = provider_tool_output(&provider, "call_terminal_input")?;
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["done"], true);
    assert!(result["output"]
        .as_str()
        .is_some_and(|text| text.contains("reply=seat")));
    let history = json(
        address,
        "GET",
        &format!("/api/session/{session}/message"),
        "",
    )
    .to_string();
    assert!(history.contains("reply=seat"), "{history}");
    child.stop_after_witness(root);
    drop(child);
    let mut child = layout.spawn(provider.address);
    let address = await_ready(root, &mut child);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"poll the old handle after restart"}"#,
    );
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 5);
    let outcome = provider_tool_text(&provider, "call_terminal_reopen")?;
    assert!(
        outcome.contains("terminal exited with status 0"),
        "{outcome}"
    );
    assert!(outcome.contains("no input was delivered"), "{outcome}");
    child.stop_after_witness(root);
    drop(child);
    process_fixture::cleanup(&base);
    Ok(())
}

#[test]
fn readiness_poll_returns_the_full_banner_while_running() -> Result<(), Box<dyn std::error::Error>>
{
    let _journey = process_journey_custody();
    let base = root("terminal-readiness");
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 200_000);
    let root = layout.service.as_path();
    unattended(root);
    let command = r"until test -f start; do sleep 0.01; done
        sleep 0.15; printf 'READY\n'; sleep 0.01; printf 'listening\n'; read -r stop";
    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "call_start",
            tool: "exec_command",
            arguments: serde_json::json!({"cmd":command,"yield_time_ms":250,"timeout_ms":15_000}),
        },
        Script::ForRequest(|body| Script::ToolInput {
            call: "call_ready",
            tool: "write_stdin",
            arguments: serde_json::json!({"chars":"","yield_time_ms":5_000,"return_on_output":true,
                "session_id":provider_fixture::terminal_provider::operation_from_body(body, "call_start").ok()}),
        }),
        Script::TerminalInput {
            call: "call_stop",
            source_call: "call_start",
            chars: "stop\n",
        },
        Script::Success,
    ]);
    let mut child = layout.spawn(provider.address);
    let address = await_ready(root, &mut child);
    let session = create_in(address, &layout.workspace);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"wait for readiness"}"#,
    );
    // Release the child only once exec_command has returned its session_id.
    wait_calls(&provider.calls, 2);
    let start = tokio::time::Instant::now();
    fs::write(layout.workspace.join("start"), "")?;
    wait_calls(&provider.calls, 3);
    let elapsed = start.elapsed();
    permission_residuals::wait_session_idle(address, &session);
    let ready = provider_tool_output(&provider, "call_ready")?;
    assert_eq!(ready["output"], "READY\nlistening\n", "{ready}");
    assert_eq!(ready["done"], false);
    assert!(elapsed < Duration::from_millis(1_500), "{elapsed:?}");
    let stopped = provider_tool_output(&provider, "call_stop")?;
    assert_eq!(stopped["cleanup"], "complete", "{stopped}");
    assert_eq!(stopped["output"], "");
    child.stop_after_witness(root);
    drop(child);
    process_fixture::cleanup(&base);
    Ok(())
}

/// `grapt run` waits out a command that prints nothing, while the model polls
/// it, for longer than its quiet polls allow a turn that does nothing.
#[cfg(unix)]
#[test]
fn a_run_outlasts_its_quiet_polls_on_a_silent_terminal() -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let base = root("silent-terminal");
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 200_000);
    let root = layout.service.as_path();
    unattended(root);
    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "call_silent",
            tool: "exec_command",
            arguments: serde_json::json!({"cmd":"sleep 14; exit 3","yield_time_ms":250}),
        },
        Script::ForRequest(|body| Script::ToolInput {
            call: "call_wait",
            tool: "write_stdin",
            arguments: serde_json::json!({"chars":"","yield_time_ms":300_000,
                "session_id":provider_fixture::terminal_provider::operation_from_body(body, "call_silent").ok()}),
        }),
        Script::Success,
    ]);
    let mut child = layout.spawn(provider.address);
    let address = await_ready(root, &mut child);
    let (service, session) = (root.to_string_lossy(), create(address));
    let arguments = ["run", "--service", &service, "--session", &session, "wait"];
    let bounds = [("GRAPT_TESTKIT_QUIET_POLLS", "8")];
    let run = cli_continuity::cli_with(root, &arguments, &bounds);
    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let bodies = locked(&provider.bodies).clone();
    let waited = bodies.last().ok_or("no request followed the wait")?;
    assert!(waited.contains(r#"\"exit_code\":3"#), "{waited}");
    child.stop_after_witness(root);
    drop(child);
    process_fixture::cleanup(&base);
    Ok(())
}
