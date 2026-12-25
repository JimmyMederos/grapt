//! End-to-end service tests for the user-owned `https_proxy` setting.

use super::*;
use std::io::ErrorKind;

fn set_user_proxy(service: &Path, proxy: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let path = service.join("grapt.jsonc");
    let mut cfg: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    if let Some(obj) = cfg.as_object_mut() {
        if let Some(u) = proxy {
            obj.insert("https_proxy".into(), u.into());
        } else {
            obj.remove("https_proxy");
        }
    }
    Ok(fs::write(path, cfg.to_string())?)
}

fn assert_startup_refuses(
    base: &Path,
    service: &Path,
    provider: SocketAddr,
    (user, secret): (&str, &str),
) -> Result<(), Box<dyn std::error::Error>> {
    let out = Command::new(shipped_cli::product_binary())
        .args(["serve-terminal", "--service"])
        .arg(service)
        .args(["--port", "0"])
        .env("GRAPT_TEST_HOME", base)
        .env("GRAPT_CONFIG_DIR", base.join("config"))
        .env("GRAPT_LIVE_HEADLESS_LOOPBACK", format!("http://{provider}"))
        .stdin(Stdio::null())
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success()
            && stderr.contains("grapt.jsonc")
            && stderr.contains("https_proxy must use http:// or https://"),
        "{stderr}"
    );
    assert!(
        !stderr.contains(secret) && !stderr.contains(user),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn user_only_https_proxy_enforces_trust_boundary_loopback_bypass_and_redaction(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let base = root("https-proxy-e2e");
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    context_quality::configure_anthropic(&layout.service, 200_000);
    let ans = || context_quality::anthropic_text("ok", serde_json::json!({"input_tokens": 20}));
    let provider = ProviderFixture::start(vec![ans(), ans(), ans()]);
    let trap = std::net::TcpListener::bind("127.0.0.1:0")?;
    trap.set_nonblocking(true)?;
    let (trap_addr, user, secret) = (
        trap.local_addr()?,
        "secret-proxy-user",
        "ultra-secret-proxy-pass-999",
    );
    let (trap_url, bad_proxy) = (
        format!("http://{trap_addr}"),
        format!("socks5://{user}:{secret}@proxy.example.test:1080"),
    );

    fs::create_dir_all(layout.workspace.join(".grapt"))?;
    let w = |p: PathBuf, v: &str| fs::write(p, format!(r#"{{"https_proxy":"{v}"}}"#));
    w(layout.workspace.join("grapt.json"), &trap_url)?;
    w(layout.workspace.join(".grapt/grapt.json"), &bad_proxy)?;

    set_user_proxy(
        &layout.service,
        Some(&format!("http://{user}:{secret}@{trap_addr}")),
    )?;
    let mut child = layout.spawn_controlled_with(
        provider.address,
        &[("HTTPS_PROXY", &trap_url), ("ALL_PROXY", &trap_url)],
    );
    let address = await_ready(&layout.service, &mut child);
    assert_eq!(json(address, "GET", "/api/health", "")["healthy"], true);
    let prompt = |addr: SocketAddr, s: &str, text: &str| {
        json(addr, "POST", &format!("/api/session/{s}/prompt"), text)
    };
    let session = create_in(address, &layout.workspace);
    context_quality::select_anthropic(address, &session);
    prompt(address, &session, r#"{"text":"hello"}"#);
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(locked(&provider.bodies).len(), 1);
    assert!(matches!(trap.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock));

    set_user_proxy(&layout.service, Some(&bad_proxy))?;
    let blocked = create_in(address, &layout.workspace);
    context_quality::select_anthropic(address, &blocked);
    let answer = prompt(address, &blocked, r#"{"text":"refuse"}"#);
    let expected = grapt_extensions::refusal_text(
        "https_proxy must use http:// or https://",
        &layout.service.join("grapt.jsonc"),
    );
    let reason = answer["queued"]["reason"]
        .as_str()
        .ok_or("missing refusal")?;
    assert!(reason == expected && !reason.contains(secret) && !reason.contains(user));
    child.stop_after_witness(&layout.service);
    drop(child);

    assert_startup_refuses(&base, &layout.service, provider.address, (user, secret))?;

    set_user_proxy(&layout.service, None)?;
    let mut child = layout.spawn(provider.address);
    let address = await_ready(&layout.service, &mut child);
    prompt(address, &blocked, r#"{"text":"recovered"}"#);
    permission_residuals::wait_session_idle(address, &blocked);
    assert_eq!(locked(&provider.bodies).len(), 3);
    assert!(matches!(trap.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock));
    child.stop_after_witness(&layout.service);
    drop(child);
    process_fixture::cleanup(&base);
    Ok(())
}
