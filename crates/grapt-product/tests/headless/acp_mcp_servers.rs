//! The MCP servers an ACP client gives one Session are that Session's alone,
//! and the servers of the folder stay everyone's.
#![cfg(target_os = "linux")]

use super::acp_process::{now, AcpObserved, AcpProcess, ACP_FRAMES};
use super::*;
use serde_json::{json as value, Value};
use std::collections::BTreeSet;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Client {
    acp: AcpProcess,
    root: PathBuf,
    id: u64,
}

impl Client {
    fn new(acp: AcpProcess, root: &Path) -> TestResult<(Self, Value)> {
        let mut client = Self {
            acp,
            root: root.to_owned(),
            id: 0,
        };
        let capabilities = value!({"protocolVersion": 1, "clientCapabilities": {}});
        let initialized = client.call("initialize", capabilities)?;
        Ok((client, initialized))
    }

    /// Another client of a service that is already running.
    fn connect(fixture: &process_fixture::SiblingWorkspace) -> TestResult<Self> {
        let binary = shipped_cli::product_binary().with_file_name("grapt");
        let mut command = Command::new(binary);
        command.args(["acp", "--service"]).arg(&fixture.service);
        let acp = AcpProcess::spawn(command, ACP_FRAMES);
        Ok(Self::new(acp, &fixture.workspace)?.0)
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.id += 1;
        let deadline = now() + Duration::from_secs(60);
        let mut observed = AcpObserved::default();
        self.acp
            .request(self.id, method, params, deadline, &mut observed)
    }

    /// Attach a Session through `method`, its servers each `(name, peer)`.
    fn open(
        &mut self,
        method: &str,
        servers: &[(&str, &str)],
        from: Option<&str>,
    ) -> TestResult<String> {
        let server = |(name, peer): &(&str, &str)| {
            let (command, args) = peer_command(&self.root.join(peer));
            value!({"name": name, "command": command, "args": args, "env": []})
        };
        let servers = servers.iter().map(server).collect::<Vec<_>>();
        let mut params = value!({"cwd": self.root, "mcpServers": servers});
        if let Some(from) = from {
            params["sessionId"] = value!(from);
        }
        let opened = self.call(method, params)?;
        let session = opened["sessionId"].as_str().or(from);
        Ok(session.ok_or("no sessionId")?.to_owned())
    }

    fn prompt(&mut self, session: &str) -> Result<Value, String> {
        let prompt = value!([{"type": "text", "text": "go"}]);
        self.call(
            "session/prompt",
            value!({"sessionId": session, "prompt": prompt}),
        )
    }
}

fn peer_command(root: &Path) -> (&'static str, Vec<PathBuf>) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../grapt-mcp/tests/support/mcp-producer-version-peer.py");
    ("python3", vec![script, root.to_owned()])
}

fn prepare_peers(root: &Path, peers: &[&str]) -> TestResult {
    for peer in peers {
        fs::create_dir_all(root.join(peer))?;
        fs::write(root.join(peer).join("generation"), peer)?;
    }
    Ok(())
}

/// The process of a peer that started exactly once.
fn started(root: &Path, peer: &str) -> TestResult<String> {
    let starts = fs::read_to_string(root.join(peer).join("starts"))?;
    assert_eq!(starts.lines().count(), 1, "{peer} was started again");
    Ok(starts.trim().to_owned())
}

fn running(pid: &str) -> bool {
    Path::new("/proc").join(pid).exists()
}

/// Whether `pid` ends well before the service's window grace could end it.
fn ends(pid: &str) -> bool {
    let (bound, poll) = (Duration::from_secs(10), Duration::from_millis(20));
    permission_residuals::wait_until(bound, poll, || !running(pid)).is_some()
}

fn lines(path: PathBuf) -> usize {
    fs::read_to_string(path).map_or(0, |text| text.lines().count())
}

/// The servers whose `reader` tool one provider request offered.
fn offered(body: &str) -> TestResult<BTreeSet<String>> {
    let body: Value = serde_json::from_str(body)?;
    let tools = body["tools"].as_array().ok_or("no tools")?;
    let names = tools.iter().filter_map(|tool| tool["name"].as_str());
    let servers = names.filter_map(|name| name.strip_suffix("_reader"));
    Ok(servers.map(str::to_owned).collect())
}

fn read_bridge(call: &'static str) -> Script {
    Script::ToolInput {
        call,
        tool: "bridge_reader",
        arguments: value!({}),
    }
}

#[test]
fn acp_mcp_servers_serve_only_the_session_they_were_given_to() -> TestResult {
    let _journey = process_journey_custody();
    let root = root("acp-mcp-servers");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 200_000);
    prepare_peers(&root, &["alice", "bob", "shared"])?;
    let (command, args) = peer_command(&root.join("shared"));
    let command = [vec![PathBuf::from(command)], args].concat();
    let shared = value!({"type": "local", "command": command, "codemode": false});
    fs::create_dir_all(root.join("global-config"))?;
    fs::write(
        root.join("global-config/grapt.json"),
        value!({"mcp": {"servers": {"shared": shared}}}).to_string(),
    )?;
    let provider = ProviderFixture::start(vec![
        read_bridge("call_alice"),
        Script::SuccessText("done"),
        read_bridge("call_bob"),
        Script::SuccessText("done"),
        read_bridge("call_plain"),
        Script::SuccessText("done"),
        Script::SuccessText("done"),
    ]);
    let acp = AcpProcess::start(&root, provider.address, ACP_FRAMES);
    let (mut client, initialized) = Client::new(acp, &root)?;
    assert_eq!(
        initialized["agentCapabilities"]["mcpCapabilities"]["_meta"]["grapt/mcpServers"],
        value!({"scope": "session", "normalizedCwd": true})
    );

    let alice = client.open("session/new", &[("bridge", "alice")], None)?;
    let bob = client.open("session/new", &[("bridge", "bob")], None)?;
    let plain = client.open("session/new", &[], None)?;
    client.prompt(&alice)?;
    let calls = |peer: &str| lines(root.join(peer).join("calls"));
    assert_eq!((calls("alice"), calls("bob")), (1, 0));
    client.prompt(&bob)?;
    assert_eq!((calls("alice"), calls("bob")), (1, 1));
    client.prompt(&plain)?;
    assert_eq!((calls("alice"), calls("bob")), (1, 1), "a stranger's call");
    let fork = client.open("session/fork", &[], Some(&alice))?;
    client.prompt(&fork)?;

    let bodies = locked(&provider.bodies).clone();
    let seen = bodies.iter().map(|body| offered(body));
    let seen = seen.collect::<TestResult<Vec<_>>>()?;
    let own = BTreeSet::from(["bridge".to_owned(), "shared".to_owned()]);
    let folder = BTreeSet::from(["shared".to_owned()]);
    assert_eq!(seen.len(), 7);
    assert!(seen[..4].iter().all(|tools| *tools == own), "{seen:?}");
    assert!(seen[4..].iter().all(|tools| *tools == folder), "{seen:?}");

    // Each client server started once, and ends with its own Session only.
    let (hers, his) = (started(&root, "alice")?, started(&root, "bob")?);
    assert!(running(&hers) && running(&his), "{hers:?} {his:?}");
    client.call("session/delete", value!({"sessionId": alice}))?;
    assert!(ends(&hers), "a deleted Session's server is running");
    assert!(running(&his), "another Session's server ended");
    client.acp.cleanup();
    assert!(!running(&his), "a server outlived its service");
    Ok(())
}

/// Every attach names the Session's whole set: what it repeats keeps running,
/// and what it leaves out ends then, not when the last client is long gone.
#[test]
fn an_attach_replaces_the_mcp_servers_its_session_had() -> TestResult {
    let _custody = process_journey_custody();
    let base = tempfile::tempdir()?;
    let fixture = process_fixture::SiblingWorkspace::prepare(&base.path().join("mcp"), 120_000);
    let root = fixture.workspace.as_path();
    prepare_peers(root, &["first", "second", "third", "fourth"])?;
    let provider = ProviderFixture::start((0..5).map(|_| Script::SuccessText("done")).collect());
    let mut service = fixture.spawn_controlled_with(provider.address, &[]);
    let _address = await_ready(&fixture.service, &mut service);
    let mut client = Client::connect(&fixture)?;
    let session = client.open("session/new", &[("bridge", "first")], None)?;
    client.prompt(&session)?;
    let first = started(root, "first")?;
    client.open("session/load", &[("bridge", "first")], Some(&session))?;
    assert!(running(&first), "an unchanged server was stopped");
    started(root, "first")?;

    client.open("session/load", &[], Some(&session))?;
    assert!(ends(&first), "a load without servers left one running");
    client.prompt(&session)?;

    client.open("session/resume", &[("bridge", "second")], Some(&session))?;
    let second = started(root, "second")?;
    client.open("session/resume", &[("renamed", "third")], Some(&session))?;
    assert!(ends(&second), "a renamed server's old name is running");
    client.prompt(&session)?;
    let third = started(root, "third")?;

    // Another client takes over within the grace: the same set is not
    // restarted, and then its own set is the only one.
    client.acp.close_input_and_wait();
    let mut client = Client::connect(&fixture)?;
    client.open("session/resume", &[("renamed", "third")], Some(&session))?;
    assert!(running(&third), "a handoff restarted an unchanged server");
    client.prompt(&session)?;
    started(root, "third")?;
    client.open("session/load", &[("bridge", "fourth")], Some(&session))?;
    assert!(ends(&third), "the previous client's server is running");
    client.prompt(&session)?;
    let fourth = started(root, "fourth")?;
    assert!(running(&fourth));

    let bodies = locked(&provider.bodies).clone();
    let seen = bodies.iter().map(|body| offered(body));
    let seen = seen.collect::<TestResult<Vec<_>>>()?;
    let only = |name: &str| BTreeSet::from([name.to_owned()]);
    let expected = [
        only("bridge"),
        BTreeSet::new(),
        only("renamed"),
        only("renamed"),
        only("bridge"),
    ];
    assert_eq!(seen, expected);
    client.acp.cleanup();
    service.stop_after_witness(&fixture.service);
    Ok(())
}

/// A Session that runs without a window keeps running when a client leaves it,
/// but not the servers that client gave it.
#[test]
fn a_headless_sessions_client_takes_its_mcp_servers_with_it() -> TestResult {
    let _custody = process_journey_custody();
    let base = tempfile::tempdir()?;
    let fixture = process_fixture::SiblingWorkspace::prepare(&base.path().join("mcp"), 60_000);
    let root = fixture.workspace.as_path();
    prepare_peers(root, &["guest"])?;
    close_grace::lease::set_close_grace(&fixture.service, 500);
    let provider = ProviderFixture::start(vec![Script::SuccessText("done")]);
    let mut service = fixture.spawn_controlled_with(provider.address, &[]);
    let address = await_ready(&fixture.service, &mut service);
    let created = value!({"location": {"directory": root}}).to_string();
    let created = json(address, "POST", "/api/session", &created);
    let session = created["data"]["id"].as_str().ok_or("session id")?;
    let prompt = format!("/api/session/{session}/prompt");
    json(address, "POST", &prompt, r#"{"text":"go"}"#);
    permission_residuals::wait_session_idle(address, session);

    let mut client = Client::connect(&fixture)?;
    client.open("session/resume", &[("bridge", "guest")], Some(session))?;
    let guest = started(root, "guest")?;
    assert!(running(&guest));
    client.acp.close_input_and_wait();
    assert!(ends(&guest), "the server outlived the client that gave it");
    service.stop_after_witness(&fixture.service);
    Ok(())
}
