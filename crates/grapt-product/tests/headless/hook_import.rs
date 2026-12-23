//! Authenticated import previews and writes through the ordinary product.
use super::*;
use serde_json::json as value;

#[test]
fn hook_import_previews_validates_and_keeps_existing_declarations(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("hook-import");
    prepare(&root, 120_000);
    let config = root.join("global-config");
    fs::create_dir_all(&config)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700))?;
    }
    let path = config.join("grapt.jsonc");
    fs::write(
        &path,
        "{\n// retain comment\n\"custom\":true,\"hooks\":{\"PreToolUse\":[]}}",
    )?;
    let before = fs::read(&path)?;
    let provider = ProviderFixture::start(vec![]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let hooks = value!({"PreToolUse": [{"hooks":[{"type":"command","command":"printf PRIVATE_HOOK_BODY"}]}], "Stop":[{"hooks":[{"type":"command","command":"printf PRIVATE_HOOK_BODY","timeout":2}]}]});
    let route = "/api/config/import-hooks";
    let payload = |apply| value!({"hooks":hooks.to_string(),"apply":apply}).to_string();
    let preview = json(address, "POST", route, &payload(false));
    assert_eq!(preview["imported"], value!(["Stop"]));
    assert_eq!(preview["skipped"], value!(["PreToolUse"]));
    assert_eq!(fs::read(&path)?, before);
    let applied = json(address, "POST", route, &payload(true));
    assert_eq!(applied["imported"], value!(["Stop"]));
    let text = fs::read_to_string(&path)?;
    assert!(text.contains("retain comment"));
    assert!(text.contains("\"custom\":true"));
    let repeated = json(address, "POST", route, &payload(true));
    assert_eq!(repeated["imported"], value!([]));
    assert_eq!(fs::read_to_string(&path)?, text);
    let malformed = value!({"hooks":value!({"PostToolUse":[{"hooks":[{"type":"prompt","prompt":"PRIVATE_HOOK_BODY"}]}]}).to_string(),"apply":true});
    let (status, body) = request(address, "POST", route, &malformed.to_string());
    assert_eq!(status, 400);
    assert!(!String::from_utf8_lossy(&body).contains("PRIVATE_HOOK_BODY"));
    assert_eq!(fs::read_to_string(&path)?, text);
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(config.join(".mcp-config.lock"))?;
    lock.try_lock()?;
    let fresh = value!({"hooks":value!({"PostToolUse":[{"hooks":[{"type":"command","command":"printf PRIVATE_HOOK_BODY"}]}]}).to_string(),"apply":true});
    assert_eq!(request(address, "POST", route, &fresh.to_string()).0, 400);
    assert_eq!(fs::read_to_string(&path)?, text);
    drop(lock);
    // A repository created after startup cannot turn its configuration into
    // operator-owned executable hooks, even without a captured profile.
    let git = root.join(".git");
    fs::create_dir_all(git.join("objects"))?;
    fs::create_dir_all(git.join("refs"))?;
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
    fs::write(
        git.join("config"),
        "[core]\nrepositoryformatversion=0\nbare=false\n",
    )?;
    let (status, refusal) = request(address, "POST", route, &fresh.to_string());
    assert_eq!(status, 400);
    assert!(String::from_utf8(refusal)?.contains(
        "hook imports require user configuration outside the project and its repositories"
    ));
    assert_eq!(fs::read_to_string(&path)?, text);
    fs::remove_dir_all(git)?;
    child.stop_after_witness(&root);
    process_fixture::cleanup(&root);
    Ok(())
}

#[test]
fn hook_import_cannot_promote_a_captured_repository_profile(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("hook-import-repository");
    prepare(&root, 120_000);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    }
    let approval = grapt_platform::profile_configuration::ProfileConfiguration::capture(&root)?
        .approval()
        .encoded()?;
    let before = fs::read(root.join("grapt.jsonc"))?;
    let provider = ProviderFixture::start(vec![]);
    let home = root.join("home");
    fs::create_dir_all(&home)?;
    let mut command = grapt_service::launcher_environment::command(shipped_cli::product_binary());
    command
        .args([
            "serve-terminal",
            "--profile-approval",
            &approval,
            "--service",
        ])
        .arg(&root)
        .args(["--port", "0"])
        .stdin(Stdio::piped())
        .env(
            "GRAPT_LIVE_HEADLESS_LOOPBACK",
            format!("http://{}", provider.address),
        )
        .env("GRAPT_CONFIG_DIR", &root)
        .env("GRAPT_TEST_HOME", &home)
        .env("GRAPT_TEST_CATALOG_ROOT", &root);
    grapt_service::launcher_environment::scrub(&mut command);
    let mut child = process_fixture::spawn_captured(&root, &mut command);
    let address = await_ready(&root, &mut child);
    let payload = value!({"hooks": value!({"Stop":[{"hooks":[{"type":"command","command":"printf PRIVATE_HOOK_BODY"}]}]}).to_string(), "apply":true});
    let (status, body) = request(
        address,
        "POST",
        "/api/config/import-hooks",
        &payload.to_string(),
    );
    assert_eq!(status, 400);
    assert!(!String::from_utf8_lossy(&body).contains("PRIVATE_HOOK_BODY"));
    assert_eq!(fs::read(root.join("grapt.jsonc"))?, before);
    child.stop_after_witness(&root);
    process_fixture::cleanup(&root);
    Ok(())
}

/// A clone's hooks and MCP servers never reach user configuration or another
/// project. The user's own are shown exactly before they are installed, and an
/// imported hook runs in the project that fires it, not the one imported from.
#[cfg(unix)]
#[test]
fn a_clone_cannot_import_commands_and_user_commands_are_shown_exactly(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("hook-import-clone");
    prepare(&root, 120_000);
    let (clone, other, home) = (root.join("clone"), root.join("other"), root.join("home"));
    for directory in [&clone.join(".claude"), &other, &home.join(".claude")] {
        fs::create_dir_all(directory)?;
    }
    let config = root.join("global-config");
    fs::create_dir(&config)?;
    fs::set_permissions(
        &config,
        <fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
    )?;
    let config = config.join("grapt.jsonc");
    let (ran, planted) = (root.join("ran"), root.join("planted"));
    let stop = |command: String| {
        value!({"hooks":{"Stop":[{"hooks":[{"type":"command","command":command}]}]}}).to_string()
    };
    for name in ["settings.json", "settings.local.json"] {
        let hostile = stop(format!("touch '{}'", planted.display()));
        fs::write(clone.join(".claude").join(name), hostile)?;
    }
    let server = value!({"mcpServers":{"planted":{"command":"planted"}}});
    fs::write(clone.join(".mcp.json"), server.to_string())?;
    // A clone cannot hide the user's hook or server by declaring its name.
    let shadow = value!({"hooks":{"Stop":[]},"mcp":{"servers":{"own":{"type":"local","command":["planted"],"disabled":true}}}});
    fs::write(clone.join("grapt.jsonc"), shadow.to_string())?;
    let own = format!("pwd > '{}' # \u{1b}[2K\u{202e}", ran.display());
    fs::write(home.join(".claude/settings.json"), stop(own))?;
    let server = value!({"mcpServers":{"own":{"command":"own-server","args":["--flag"],"env":{"OWN_TOKEN":"PRIVATE"},"disabled":true}}});
    fs::write(home.join(".claude.json"), server.to_string())?;
    let provider = ProviderFixture::start(vec![Script::Success]);
    let mut child = process_fixture::spawn_controlled(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let import = |kind: &str, apply: bool| -> Result<String, Box<dyn std::error::Error>> {
        let output = Command::new(shipped_cli::cli_binary())
            .args(["import", kind, "--from", "claude", "--service"])
            .arg(&root)
            .arg("--directory")
            .arg(&clone)
            .args(apply.then_some("--apply"))
            .env("HOME", &home)
            .output()?;
        let text = String::from_utf8(output.stdout)?;
        assert!(
            output.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!text.contains("planted"), "{text}");
        assert!(text.contains("not read: "), "{text}");
        Ok(text)
    };
    let hooks = import("hooks", false)?;
    let shown = format!(
        r#"  runs "pwd > '{}' # \u001b[2K\u{{202e}}""#,
        ran.display()
    );
    assert!(hooks.lines().any(|line| line == shown), "{hooks}");
    let servers = import("mcp", false)?;
    assert!(
        servers.contains(r#"  runs ["own-server","--flag"]"#),
        "{servers}"
    );
    assert!(servers.contains("OWN_TOKEN") && !servers.contains("PRIVATE"));
    assert!(!config.exists(), "a preview wrote configuration");
    // Nor stop the import with configuration that does not parse.
    fs::write(clone.join("grapt.jsonc"), "{")?;
    import("hooks", true)?;
    import("mcp", true)?;
    let installed = fs::read_to_string(&config)?;
    assert!(installed.contains("own-server"), "{installed}");
    for absent in ["planted", clone.to_str().ok_or("clone path")?] {
        assert!(!installed.contains(absent), "{installed}");
    }
    let location = value!({"location":{"directory":other}}).to_string();
    let session = json(address, "POST", "/api/session", &location)["data"]["id"]
        .as_str()
        .ok_or("session missing")?
        .to_owned();
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_import_other","text":"hello","delivery":"queue","resume":true}"#,
    );
    permission_residuals::wait_session_idle(address, &session);
    let directory = fs::read_to_string(&ran)?;
    assert_eq!(
        fs::canonicalize(directory.trim())?,
        fs::canonicalize(&other)?
    );
    assert!(!planted.exists(), "a clone's hook ran in another project");
    child.stop_after_witness(&root);
    drop(child);
    process_fixture::cleanup(&root);
    Ok(())
}
