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
    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.id += 1;
        let deadline = now() + Duration::from_secs(60);
        let mut observed = AcpObserved::default();
        self.acp
            .request(self.id, method, params, deadline, &mut observed)
    }

    /// Open a Session through `method`, its servers one `bridge` for `peer`.
    fn open(&mut self, method: &str, peer: Option<&str>, from: Option<&str>) -> TestResult<String> {
        let servers = peer.map(|peer| {
            let (command, args) = peer_command(&self.root.join(peer));
            value!({"name": "bridge", "command": command, "args": args, "env": []})
        });
        let servers = servers.into_iter().collect::<Vec<_>>();
        let mut params = value!({"cwd": self.root, "mcpServers": servers});
        if let Some(from) = from {
            params["sessionId"] = value!(from);
        }
        let opened = self.call(method, params)?;
        Ok(opened["sessionId"]
            .as_str()
            .ok_or("no sessionId")?
            .to_owned())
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
    for peer in ["alice", "bob", "shared"] {
        fs::create_dir_all(root.join(peer))?;
        fs::write(root.join(peer).join("generation"), peer)?;
    }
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
    let mut client = Client {
        acp: AcpProcess::start(&root, provider.address, ACP_FRAMES),
        root: root.clone(),
        id: 0,
    };
    let capabilities = value!({"protocolVersion": 1, "clientCapabilities": {}});
    let initialized = client.call("initialize", capabilities)?;
    assert_eq!(
        initialized["agentCapabilities"]["mcpCapabilities"]["_meta"]["grapt/mcpServers"],
        value!({"scope": "session", "normalizedCwd": true})
    );

    let alice = client.open("session/new", Some("alice"), None)?;
    let bob = client.open("session/new", Some("bob"), None)?;
    let plain = client.open("session/new", None, None)?;
    client.prompt(&alice)?;
    let calls = |peer: &str| lines(root.join(peer).join("calls"));
    assert_eq!((calls("alice"), calls("bob")), (1, 0));
    client.prompt(&bob)?;
    assert_eq!((calls("alice"), calls("bob")), (1, 1));
    client.prompt(&plain)?;
    assert_eq!((calls("alice"), calls("bob")), (1, 1), "a stranger's call");
    let fork = client.open("session/fork", None, Some(&alice))?;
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
    let pid = |peer: &str| fs::read_to_string(root.join(peer).join("starts"));
    let running = |pid: &str| Path::new("/proc").join(pid.trim()).exists();
    let (hers, his) = (pid("alice")?, pid("bob")?);
    assert!(running(&hers) && running(&his), "{hers:?} {his:?}");
    client.call("session/delete", value!({"sessionId": alice}))?;
    let ended = permission_residuals::wait_until(
        Duration::from_secs(10),
        Duration::from_millis(20),
        || !running(&hers),
    );
    assert!(ended.is_some(), "a deleted Session's server is running");
    assert!(running(&his), "another Session's server ended");
    client.acp.cleanup();
    assert!(!running(&his), "a server outlived its service");
    Ok(())
}
