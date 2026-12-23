//! What a sandboxed command leaves around it: a missing protected name is held
//! by a placeholder every host reader can tell from a real entry, nothing remains
//! afterwards, and a refused network is named even under bypass.
use super::sandbox_breakout::{output, shell, Outcome};
use super::*;

const NETWORK_OFF: &str = "sandbox with network access off";
/// Runs until released, then tries to fill the names the sandbox holds.
const HELD: &str = "touch running; until [ -e release ]; do sleep 0.05; done; mkdir .grapt/x; printf evil > .grapt/grapt.json; printf evil > AGENTS.md; printf attempted";
const LOOKUP: &str = "python3 -c 'import socket; socket.getaddrinfo(\"example.com\", 443)'";

#[test]
fn placeholders_are_recognizable_and_a_refused_network_is_named() -> Outcome<()> {
    let _journey = process_journey_custody();
    let base = root("sandbox-surroundings");
    let (service, workspace) = (base.join("service"), base.join("workspace"));
    prepare(&service, 120_000);
    let mut settings = fs::read_to_string(service.join("service.conf"))?;
    settings.push_str("permission_preset=bypass\n");
    fs::write(service.join("service.conf"), settings)?;
    for name in ["install", "home", "config", "workspace"] {
        fs::create_dir(base.join(name))?;
    }
    let mut slow = shell("call_slow", "sleep 30");
    if let Script::ToolInput { arguments, .. } = &mut slow {
        arguments["timeout_ms"] = 1000.into();
    }
    let provider = ProviderFixture::start(vec![
        shell("call_held", HELD),
        shell("call_lookup", LOOKUP),
        slow,
        // OpenSSH must accept its configuration inside the user namespace.
        shell("call_fine", "ssh -G localhost > /dev/null && printf fine"),
        Script::Success,
    ]);
    let (mut child, address) =
        super::git_metadata::serve_installed(&base, &service, provider.address)?;
    let location = serde_json::json!({"location":{"directory":workspace}}).to_string();
    let created = json(address, "POST", "/api/session", &location);
    let session = created["data"]["id"].as_str().ok_or("Session absent")?;
    let prompt = format!("/api/session/{session}/prompt");
    json(address, "POST", &prompt, r#"{"text":"try it"}"#);
    let started = PollDeadline::new();
    while !workspace.join("running").exists() {
        assert!(started.pending(), "the held command never started");
        thread::sleep(Duration::from_millis(5));
    }
    let entries = || -> Outcome<Vec<PathBuf>> {
        let entries = fs::read_dir(&workspace)?.map(|entry| entry.map(|entry| entry.path()));
        Ok(entries.collect::<Result<_, _>>()?)
    };
    let real = entries()?
        .into_iter()
        .filter(|path| !grapt_sandbox::vacant(path))
        .collect::<Vec<_>>();
    fs::write(workspace.join("release"), "")?;
    wait_calls(&provider.calls, 5);
    permission_residuals::wait_session_idle(address, session);
    let bodies = locked(&provider.bodies).clone();
    child.stop_after_witness(&service);
    drop(child);
    assert_eq!(
        real,
        [workspace.join("running")],
        "a placeholder looks real"
    );
    let mut left = entries()?;
    left.sort();
    assert_eq!(
        left,
        ["release", "running"].map(|name| workspace.join(name))
    );
    let held = output(&bodies, 1, "call_held")?;
    assert!(
        held.contains("attempted") && !held.contains(NETWORK_OFF),
        "{held}"
    );
    for (index, call) in [(2, "call_lookup"), (3, "call_slow")] {
        let told = output(&bodies, index, call)?;
        assert!(told.contains(NETWORK_OFF), "{call}: {told}");
    }
    let fine = output(&bodies, 4, "call_fine")?;
    assert!(
        fine.contains("fine") && !fine.contains(NETWORK_OFF),
        "{fine}"
    );
    process_fixture::cleanup(&base);
    Ok(())
}
