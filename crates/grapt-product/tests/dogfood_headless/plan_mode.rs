use super::acp_process::{now, AcpObserved, AcpProcess, ACP_FRAMES};
use super::*;
use serde_json::{json, Value};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const READ: &str = "call_plan_read";
const GIT: &str = "call_plan_git";
const WRITE_PLAN: &str = "call_plan_write";
const SHELL_PLAN: &str = "call_plan_shell";
const WRITE_IMPLEMENT: &str = "call_implement_write";
const SHELL_IMPLEMENT: &str = "call_implement_shell";

#[test]
fn cli_plan_mode_refuses_mutations_until_implement() -> TestResult {
    exercise(EntryPoint::Cli)
}

#[test]
fn acp_plan_mode_survives_resume_and_refuses_mutations_until_implement() -> TestResult {
    exercise(EntryPoint::Acp)
}

#[derive(Clone, Copy)]
enum EntryPoint {
    Cli,
    Acp,
}

fn exercise(entry: EntryPoint) -> TestResult {
    let _custody = process_journey_custody();
    let base = tempfile::tempdir()?;
    let fixture = process_fixture::SiblingWorkspace::prepare(&base.path().join("plan"), 60_000);
    fs::write(fixture.workspace.join("readable"), b"PLAN_READ_WITNESS")?;
    let git = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&fixture.workspace)
        .status()?;
    assert!(git.success(), "failed to initialize the Git fixture: {git}");
    let settings = fixture.service.join("service.conf");
    let mut config = fs::read_to_string(&settings)?;
    config.push_str("permission_preset=bypass\n");
    fs::write(settings, config)?;

    let provider = ProviderFixture::start(vec![
        Script::ToolRead {
            call: READ,
            path: "readable",
        },
        tool(GIT, "shell", json!({"command": "git status --short"})),
        tool(
            WRITE_PLAN,
            "write",
            json!({"path":"file-effect","content":"file witness"}),
        ),
        tool(
            SHELL_PLAN,
            "shell",
            json!({"command":"git status --short && printf shell-witness > shell-effect"}),
        ),
        Script::SuccessText("plan ready"),
        tool(
            WRITE_IMPLEMENT,
            "write",
            json!({"path":"file-effect","content":"file witness"}),
        ),
        tool(
            SHELL_IMPLEMENT,
            "shell",
            json!({"command":"git status --short && printf shell-witness > shell-effect"}),
        ),
        Script::SuccessText("implementation done"),
    ]);
    let mut service = fixture.spawn_controlled_with(provider.address, &[]);
    let address = await_ready(&fixture.service, &mut service);
    let binary = shipped_cli::product_binary().with_file_name("grapt");
    let session = match entry {
        EntryPoint::Cli => {
            let created = json(
                address,
                "POST",
                "/api/session",
                &json!({"location":{"directory": fixture.workspace}}).to_string(),
            );
            let session = session_id(&created["data"], "id")?;
            run_cli(
                &binary,
                &fixture,
                session,
                &["--mode", "plan", "--dangerously-bypass-permissions"],
            )?;
            assert_planning(address, session, &fixture, &provider)?;
            run_cli(&binary, &fixture, session, &["--mode", "implement"])?;
            session.to_owned()
        }
        EntryPoint::Acp => {
            let mut acp = connect_acp(&binary, &fixture);
            let mut observed = AcpObserved::default();
            let mut request = |id, method, params| {
                acp.request(
                    id,
                    method,
                    params,
                    now() + Duration::from_secs(12),
                    &mut observed,
                )
            };
            request(
                1,
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
            )?;
            let created = request(
                2,
                "session/new",
                json!({"cwd":fixture.workspace, "mcpServers":[]}),
            )?;
            let session = session_id(&created, "sessionId")?;
            request(
                3,
                "session/set_mode",
                json!({"sessionId":session,"modeId":"plan"}),
            )?;
            let prompt =
                json!({"sessionId":session,"prompt":[{"type":"text","text":"check effects"}]});
            assert_eq!(
                request(4, "session/prompt", prompt.clone())?["stopReason"],
                "end_turn"
            );
            assert_eq!(observed.permissions, 0);
            acp.cleanup();
            assert_planning(address, session, &fixture, &provider)?;

            let mut acp = connect_acp(&binary, &fixture);
            let mut request = |id, method, params| {
                acp.request(
                    id,
                    method,
                    params,
                    now() + Duration::from_secs(12),
                    &mut observed,
                )
            };
            request(
                1,
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
            )?;
            let resumed = request(
                2,
                "session/resume",
                json!({"sessionId":session,"cwd":fixture.workspace}),
            )?;
            assert_eq!(resumed["modes"]["currentModeId"], "plan");
            request(
                3,
                "session/set_mode",
                json!({"sessionId":session,"modeId":"default"}),
            )?;
            assert_eq!(
                request(4, "session/prompt", prompt)?["stopReason"],
                "end_turn"
            );
            session.to_owned()
        }
    };
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(
        fs::read_to_string(fixture.workspace.join("file-effect"))?,
        "file witness"
    );
    assert_eq!(
        fs::read_to_string(fixture.workspace.join("shell-effect"))?,
        "shell-witness"
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 8);
    service.stop_after_witness(&fixture.service);
    Ok(())
}

fn tool(call: &'static str, tool: &'static str, arguments: Value) -> Script {
    Script::ToolInput {
        call,
        tool,
        arguments,
    }
}

fn session_id<'a>(record: &'a Value, field: &str) -> TestResult<&'a str> {
    record[field]
        .as_str()
        .ok_or_else(|| format!("session identity missing: {record}").into())
}

fn run_cli(
    binary: &Path,
    fixture: &process_fixture::SiblingWorkspace,
    session: &str,
    flags: &[&str],
) -> TestResult {
    let output = Command::new(binary)
        .args(["run", "--service"])
        .arg(&fixture.service)
        .args(["--session", session])
        .args(flags)
        .arg("check effects")
        .current_dir(&fixture.workspace)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn connect_acp(binary: &Path, fixture: &process_fixture::SiblingWorkspace) -> AcpProcess {
    let mut command = Command::new(binary);
    command.args(["acp", "--service"]).arg(&fixture.service);
    AcpProcess::spawn(command, ACP_FRAMES)
}

fn assert_planning(
    address: SocketAddr,
    session: &str,
    fixture: &process_fixture::SiblingWorkspace,
    provider: &ProviderFixture,
) -> TestResult {
    permission_residuals::wait_session_idle(address, session);
    let record = json(address, "GET", &format!("/api/session/{session}"), "");
    assert_eq!(record["data"]["mode"], "plan");
    for path in ["file-effect", "shell-effect"] {
        assert!(
            !fixture.workspace.join(path).try_exists()?,
            "{path} ran before approval"
        );
    }
    let database = rusqlite::Connection::open_with_flags(
        fixture.service.join("database.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let refused: i64 = database.query_row(
        "SELECT count(*) FROM event
         WHERE aggregate_id = ?1 AND type = 'session.tool.terminal.1'
           AND json_extract(data, '$.call') IN (?2, ?3)
           AND json_extract(data, '$.outcome.reason') = 'plan-mode'",
        rusqlite::params![session, WRITE_PLAN, SHELL_PLAN],
        |row| row.get(0),
    )?;
    assert_eq!(refused, 2, "both mutations need typed Plan mode refusals");
    let bodies = locked(&provider.bodies);
    let continuation: Value =
        serde_json::from_str(bodies.get(4).ok_or("planning turn did not finish")?)?;
    let items = continuation["input"]
        .as_array()
        .ok_or("missing input items")?;
    for (call, detail) in [
        (READ, "PLAN_READ_WITNESS"),
        (GIT, "?? readable"),
        (WRITE_PLAN, "wait for explicit approval"),
        (SHELL_PLAN, "wait for explicit approval"),
    ] {
        let actual = items
            .iter()
            .find_map(|item| {
                (item["call_id"] == call && item["type"] == "function_call_output")
                    .then(|| item["output"].as_str())
                    .flatten()
            })
            .ok_or_else(|| format!("missing result for {call}"))?;
        assert!(actual.contains(detail), "{call}: {actual}");
    }
    Ok(())
}
