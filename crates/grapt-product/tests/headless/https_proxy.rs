//! End-to-end service tests for the user-owned `https_proxy` setting.

use super::*;
use std::io::ErrorKind;

fn set_user_proxy(service: &Path, proxy: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let path = service.join("grapt.jsonc");
    let mut cfg: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    if let Some(o) = cfg.as_object_mut() {
        match proxy {
            Some(u) => o.insert("https_proxy".into(), u.into()),
            None => o.remove("https_proxy"),
        };
    }
    Ok(fs::write(path, cfg.to_string())?)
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
    let (ta, user, secret) = (trap.local_addr()?, "secret-user", "secret-pass-999");
    let (tu, bad) = (
        format!("http://{ta}"),
        format!("socks5://{user}:{secret}@p.test:1080"),
    );
    fs::create_dir_all(layout.workspace.join(".grapt"))?;
    let w = |p: PathBuf, v: &str| fs::write(p, format!(r#"{{"https_proxy":"{v}"}}"#));
    w(layout.workspace.join("grapt.json"), &tu)?;
    w(layout.workspace.join(".grapt/grapt.json"), &bad)?;
    #[cfg(unix)]
    {
        fs::create_dir_all(base.join("config"))?;
        fs::write(base.join("dotfiles.json"), r#"{"prompt_cache_ttl":"1h"}"#)?;
        std::os::unix::fs::symlink(base.join("dotfiles.json"), base.join("config/grapt.json"))?;
    }
    set_user_proxy(
        &layout.service,
        Some(&format!("http://{user}:{secret}@{ta}")),
    )?;
    let mut child = layout.spawn_controlled_with(
        provider.address,
        &[("HTTPS_PROXY", &tu), ("ALL_PROXY", &tu)],
    );
    let addr = await_ready(&layout.service, &mut child);
    assert!(json(addr, "GET", "/api/health", "")["healthy"] == true);
    let send =
        |a: SocketAddr, s: &str, t: &str| json(a, "POST", &format!("/api/session/{s}/prompt"), t);
    let s1 = create_in(addr, &layout.workspace);
    context_quality::select_anthropic(addr, &s1);
    send(addr, &s1, r#"{"text":"hello"}"#);
    permission_residuals::wait_session_idle(addr, &s1);
    assert!(
        locked(&provider.bodies).len() == 1
            && matches!(trap.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock)
    );

    set_user_proxy(&layout.service, Some(&bad))?;
    let s2 = create_in(addr, &layout.workspace);
    context_quality::select_anthropic(addr, &s2);
    let r = send(addr, &s2, r#"{"text":"refuse"}"#)["queued"]["reason"]
        .as_str()
        .ok_or("refusal")?
        .to_owned();
    let want = grapt_extensions::refusal_text(
        "https_proxy must use http:// or https://",
        &layout.service.join("grapt.jsonc"),
    );
    assert!(r == want && !r.contains(secret) && !r.contains(user));
    child.stop_after_witness(&layout.service);
    drop(child);

    let lb = format!("http://{}", provider.address);
    let mut cmd = Command::new(shipped_cli::product_binary());
    cmd.args(["serve-terminal", "--service"])
        .arg(&layout.service)
        .args(["--port", "0"]);
    cmd.env("GRAPT_TEST_HOME", &base)
        .env("GRAPT_CONFIG_DIR", base.join("config"));
    let out = cmd
        .env("GRAPT_LIVE_HEADLESS_LOOPBACK", lb)
        .stdin(Stdio::null())
        .output()?;
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.contains("grapt.jsonc") && err.contains("http:// or https://"),
        "{err}"
    );
    assert!(!err.contains(secret) && !err.contains(user), "{err}");

    set_user_proxy(&layout.service, None)?;
    let mut child = layout.spawn(provider.address);
    let addr = await_ready(&layout.service, &mut child);
    send(addr, &s2, r#"{"text":"recovered"}"#);
    permission_residuals::wait_session_idle(addr, &s2);
    assert!(
        locked(&provider.bodies).len() == 3
            && matches!(trap.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock)
    );
    child.stop_after_witness(&layout.service);
    process_fixture::cleanup(&base);
    Ok(())
}
