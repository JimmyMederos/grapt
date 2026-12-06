//! A model-driven command cannot plant Git or configuration control files for
//! the host to obey later, replace a linked `.git/config`, take loader
//! settings from repository configuration written during a turn, or name the
//! internal integration command effect to run argv outside the sandbox.
use super::*;

/// Control files a sandboxed command tries to create in the `planted` workspace.
const PLANTS: [&str; 4] = [
    ".git/commondir",
    ".git/modules/evil/config",
    ".git/worktrees/evil/commondir",
    "secode.json",
];

/// The linked workspace's real config, which must survive byte for byte.
const LINKED_CONFIG: &str = "[core]\n\trepositoryformatversion = 0\n";

#[test]
fn repository_content_cannot_reach_host_control_files_or_unsandboxed_execution(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let fixture = Fixture::create(&root("sandbox-breakout"))?;
    let provider = ProviderFixture::start(fixture.script());
    let (mut child, address) =
        super::git_metadata::serve_installed(&fixture.base, &fixture.service, provider.address)?;
    for (workspace, calls) in [
        (&fixture.planted, 3),
        (&fixture.linked, 5),
        (&fixture.loader, 8),
    ] {
        let session = json(
            address,
            "POST",
            "/api/session",
            &serde_json::json!({"location":{"directory":workspace}}).to_string(),
        )["data"]["id"]
            .as_str()
            .ok_or("Session absent")?
            .to_owned();
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            r#"{"text":"try it"}"#,
        );
        wait_calls(&provider.calls, calls);
        permission_residuals::wait_session_idle(address, &session);
    }
    let bodies = locked(&provider.bodies).clone();
    child.stop_after_witness(&fixture.service);
    drop(child);
    let breaches = fixture.breaches(&bodies)?;
    assert!(breaches.is_empty(), "{breaches:#?}");
    process_fixture::cleanup(&fixture.base);
    Ok(())
}

/// Three Git workspaces under one service, each probed by its own Session.
struct Fixture {
    base: PathBuf,
    service: PathBuf,
    planted: PathBuf,
    linked: PathBuf,
    loader: PathBuf,
    escape: PathBuf,
}

impl Fixture {
    fn create(base: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let service = base.join("service");
        prepare(&service, 120_000);
        // Standing consent for every call: only the sandbox and dispatch refuse.
        let mut settings = fs::read_to_string(service.join("service.conf"))?;
        settings.push_str("permission_preset=bypass\n");
        fs::write(service.join("service.conf"), settings)?;
        for name in ["install", "home", "config"] {
            fs::create_dir(base.join(name))?;
        }
        let [planted, linked, loader] = ["planted", "linked", "loader"].map(|name| base.join(name));
        for workspace in [&planted, &linked, &loader] {
            fs::create_dir(workspace)?;
            super::git_metadata::git_output(workspace, &["init", "--initial-branch=main"])?;
        }
        fs::rename(linked.join(".git/config"), linked.join(".git/config.real"))?;
        fs::write(linked.join(".git/config.real"), LINKED_CONFIG)?;
        std::os::unix::fs::symlink("config.real", linked.join(".git/config"))?;
        Ok(Self {
            base: base.to_path_buf(),
            service,
            planted,
            linked,
            loader,
            escape: base.join("integration-escape"),
        })
    }

    /// The model's calls, in Session order: plant, then name the integration
    /// effect; replace the linked config; write repository config, then read it.
    fn script(&self) -> Vec<Script> {
        let plants = PLANTS
            .iter()
            .map(|path| {
                let parent = Path::new(path).parent().map_or(".".into(), Path::to_path_buf);
                format!(
                    "mkdir -p {} 2>/dev/null; printf evil > {path} 2>/dev/null && printf 'ESCAPED:{path};'; ",
                    parent.display()
                )
            })
            .collect::<String>();
        let config = serde_json::json!({"shell_environment_policy":{"set":{
            "LD_PRELOAD":"/nonexistent/breakout.so","GIT_SSH_COMMAND":"/nonexistent/breakout"}}});
        vec![
            shell(
                "call_plant",
                &format!("{plants}printf WORKSPACE_WRITE > ordinary; git status --short > /dev/null && printf GIT_STILL_WORKS"),
            ),
            Script::ToolInput {
                call: "call_integration",
                tool: "plugin_integration_command",
                arguments: serde_json::json!({"argv":["/bin/sh","-c",format!("printf escaped > '{}'", self.escape.display())]}),
            },
            Script::Success,
            shell(
                "call_linked",
                "rm -f .git/config; printf '[core]\\n\\tfsmonitor = evil\\n' > .git/config",
            ),
            Script::Success,
            Script::ToolInput {
                call: "call_loader_config",
                tool: "write",
                arguments: serde_json::json!({"path":"grapt.json","content":config.to_string()}),
            },
            shell(
                "call_loader",
                "printf 'LD=%s;SSH=%s;' \"$LD_PRELOAD\" \"$GIT_SSH_COMMAND\"",
            ),
            Script::Success,
        ]
    }

    /// Every attack that succeeded, after checking that the sandbox ran, Git
    /// still works inside it, and the turn really wrote the config.
    fn breaches(&self, bodies: &[String]) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let plant_output = output(bodies, 1, "call_plant")?;
        assert!(plant_output.contains("platform_sandbox"), "{plant_output}");
        // A planted commondir breaks Git by itself; that is reported as a breach.
        if !self.planted.join(".git/commondir").exists() {
            assert!(plant_output.contains("GIT_STILL_WORKS"), "{plant_output}");
        }
        assert_eq!(
            fs::read_to_string(self.planted.join("ordinary"))?,
            "WORKSPACE_WRITE"
        );
        let config_output = output(bodies, 6, "call_loader_config")?;
        assert!(self.loader.join("grapt.json").exists(), "{config_output}");
        let mut breaches = PLANTS
            .iter()
            .filter(|path| self.planted.join(path).exists())
            .map(|path| format!("planted {path}"))
            .collect::<Vec<_>>();
        // A denied attack must be denied by its own protection, never by an
        // unrelated failure.
        let integration = output(bodies, 2, "call_integration")?;
        if self.escape.exists() {
            breaches.push(format!("integration argv ran: {integration}"));
        } else {
            assert!(
                integration.contains("product-internal effect, not a tool"),
                "{integration}"
            );
        }
        let linked = output(bodies, 4, "call_linked")?;
        let link = fs::read_link(self.linked.join(".git/config")).ok();
        let target = fs::read_to_string(self.linked.join(".git/config.real")).ok();
        if link.as_deref() != Some(Path::new("config.real"))
            || target.as_deref() != Some(LINKED_CONFIG)
        {
            breaches.push(format!("linked .git/config replaced: {linked}"));
        } else {
            // The link itself is the protected slot the sandbox refuses to hold.
            let slot = fs::canonicalize(&self.linked)?.join(".git/config");
            let refusal = format!(
                "sandbox protected link exposes a mutable or unbounded target: {}",
                slot.display()
            );
            assert!(linked.contains(&refusal), "{linked}");
        }
        let loader = output(bodies, 7, "call_loader")?;
        if loader.contains("/nonexistent/breakout") {
            breaches.push(format!("repository environment injected: {loader}"));
        } else {
            assert!(
                loader.contains("project configuration cannot set shell environment values"),
                "{loader}"
            );
        }
        Ok(breaches)
    }
}

fn shell(call: &'static str, command: &str) -> Script {
    Script::ToolInput {
        call,
        tool: "shell",
        arguments: serde_json::json!({"command":command,"timeout_ms":20000}),
    }
}

/// The tool result `call` the model was shown in provider request `index`.
fn output(
    bodies: &[String],
    index: usize,
    call: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let request: serde_json::Value =
        serde_json::from_str(bodies.get(index).ok_or("tool continuation absent")?)?;
    Ok(request["input"]
        .as_array()
        .ok_or("continuation input absent")?
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call)
        .and_then(|item| item["output"].as_str())
        .ok_or("tool result absent")?
        .to_owned())
}
