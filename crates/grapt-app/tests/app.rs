//! The one executable, run as a user runs it: helpers and `serve` before the
//! command line, and every service a command starts hosted in its own
//! process, which a second client still attaches to over loopback.
#[path = "app/autonomous.rs"]
mod autonomous;
#[path = "app/bidi.rs"]
mod bidi;
#[path = "app/diagnostics.rs"]
mod diagnostics;
#[path = "../../grapt-runtime/tests/support/provider_wire.rs"]
mod provider_wire;
#[path = "app/service_tier.rs"]
mod service_tier;

use provider_wire::Endpoint;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type RunOut = TestResult<(ExitStatus, String, String)>;
const APP: &str = env!("CARGO_BIN_EXE_grapt");
const POLL: Duration = Duration::from_millis(50);
const HOSTED: &str = "service lifetime=embedded-owned-unlimited";
const NO_PROVIDER: &str = "no provider is connected to this profile yet";
static SCRATCH: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> TestResult<Self> {
        let n = SCRATCH.fetch_add(1, Ordering::SeqCst);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("grapt-app-{}-{n}", std::process::id()));
        fs::create_dir_all(root.join("home"))?;
        Ok(Self(root))
    }

    fn command(&self, program: &Path) -> Command {
        let (mut cmd, home) = (Command::new(program), self.0.join("home"));
        for name in "HOME XDG_CONFIG_HOME APPDATA LOCALAPPDATA USERPROFILE".split(' ') {
            cmd.env(name, &home);
        }
        grapt_service::launcher_environment::scrub(&mut cmd);
        cmd.current_dir(&self.0).stdin(Stdio::null());
        cmd
    }

    fn run_with(&self, bin: &Path, args: &[&str], env: &[(&str, &str)]) -> RunOut {
        let mut cmd = self.command(bin);
        cmd.envs(env.iter().copied()).args(args);
        self.finish(cmd)
    }

    fn run(&self, args: &[&str]) -> RunOut {
        self.run_with(Path::new(APP), args, &[])
    }

    fn run_bin(&self, name: &str, args: &[&str]) -> RunOut {
        self.run_with(&self.link(name)?, args, &[])
    }

    fn finish(&self, mut cmd: Command) -> RunOut {
        let n = SCRATCH.fetch_add(1, Ordering::SeqCst);
        let (out, err) = (self.0.join(format!("o-{n}")), self.0.join(format!("e-{n}")));
        cmd.stdout(File::create(&out)?).stderr(File::create(&err)?);
        let st = bounded(cmd.spawn()?)?;
        Ok((st, fs::read_to_string(out)?, fs::read_to_string(err)?))
    }

    fn link(&self, name: &str) -> TestResult<PathBuf> {
        let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let link = self.0.join(file);
        if !link.exists() {
            fs::copy(APP, &link)?;
        }
        Ok(link)
    }

    fn profile(&self) -> TestResult<PathBuf> {
        let p = self.0.join("profile");
        let a = ["init-profile", "--service", text(&p)?];
        let (st, o, e) = self.run_bin("grapt-server", &a)?;
        assert!(st.success(), "init-profile failed: {o}{e}");
        Ok(p)
    }

    fn refused_terminal(&self, p: &Path, env: &[(&str, &str)]) -> TestResult<(String, String)> {
        fs::write(p.join("tui.json"), "not settings")?;
        let repo = self.0.join("repository");
        fs::create_dir_all(&repo)?;
        let args = ["code", "--profile", text(p)?, text(&repo)?];
        let (st, out, err) = self.run_with(&self.link("grapt")?, &args, env)?;
        assert_eq!(st.code(), Some(1), "{out}{err}");
        expect_in(&err, "grapt-tui:");
        assert_eq!(fs::read_to_string(p.join("tui.json"))?, "not settings");
        Ok((out, err))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn bounded(mut child: Child) -> TestResult<ExitStatus> {
    for _ in 0..2400 {
        if let Some(st) = child.try_wait()? {
            return Ok(st);
        }
        std::thread::sleep(POLL);
    }
    let _ = (child.kill(), child.wait());
    Err("command exceeded its bound and was killed".into())
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let mut b = tokio::runtime::Builder::new_multi_thread();
    b.worker_threads(2).enable_all().build()
}

fn text(path: &Path) -> TestResult<&str> {
    path.to_str().ok_or_else(|| "non-Unicode test path".into())
}

fn expect_in(haystack: &str, needle: &str) {
    assert!(haystack.contains(needle), "no {needle:?} in: {haystack}");
}

fn is_hosted(p: &Path) -> TestResult<bool> {
    Ok(fs::read_to_string(p.join("logs/server.log"))?.contains(HOSTED))
}

fn embedded<'a>(verb: &'a str, service: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    let flags = [verb, "--embedded", "--service", service, "--product", APP];
    [&flags[..], rest].concat()
}

fn embedded_run<'a>(service: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    embedded("run", service, rest)
}

#[test]
fn helpers_and_serve_run_before_the_command_line() -> TestResult {
    let s = Scratch::new()?;
    let (st, out, _) = s.run(&["--external-host-capabilities"])?;
    let ok = st.success() && out.contains("\"external_host\":true");
    assert!(ok, "{out}");
    let mut clip = s.command(Path::new(APP));
    clip.arg("--clipboard-read-image").env_remove("DISPLAY");
    clip.env_remove("WAYLAND_DISPLAY");
    let (st, _, err) = s.finish(clip)?;
    let ok = matches!(st.code(), Some(0 | 1)) && !err.contains("grapt:");
    assert!(ok, "{st}: {err}");
    let (st, out, err) = s.run(&["serve-service"])?;
    assert!(!st.success() && (out + &err).contains("grapt.product.launch.v1"));
    let (st, out, err) = s.run(&["serve", "--help"])?;
    let ok = st.success() && out.contains("serve --service <root> --port 0");
    assert!(ok, "{out}{err}");
    Ok(())
}

#[test]
fn init_profile_help_and_staging_cleanup() -> TestResult {
    let s = Scratch::new()?;
    let no_runtime = &[("TOKIO_WORKER_THREADS", "0")];
    let (st, out, _) = s.run_with(Path::new(APP), &["--help"], no_runtime)?;
    assert!(st.success() && out.contains("init-profile"));
    let (st, out, err) = s.run_with(Path::new(APP), &["tui", "--version"], no_runtime)?;
    assert!(st.success() && out.starts_with("grapt-tui ") && err.is_empty());
    let (st, out, err) = s.run(&["init-profile", "--help"])?;
    let ok = st.success() && out.starts_with("usage: grapt init-profile") && err.is_empty();
    assert!(ok, "{out}{err}");
    let p = s.profile()?;
    let (st, out, err) = s.run(&["init-profile", "--service", text(&p)?])?;
    let dup = !st.success() && p.join("database.sqlite3").is_file();
    assert!(dup, "{out}{err}");
    for e in fs::read_dir(&s.0)? {
        assert!(!e?.file_name().to_string_lossy().starts_with(".grapt-init-"));
    }
    Ok(())
}

#[test]
fn cold_and_volatile_runs_are_served_in_process() -> TestResult {
    let s = Scratch::new()?;
    let p = s.profile()?;
    let (st, _, err) = s.run(&embedded_run(text(&p)?, &["hello"]))?;
    let ok = st.code() == Some(2) && err.contains(NO_PROVIDER) && is_hosted(&p)?;
    assert!(ok, "{err}");
    let prov = provider_profile(&s.0.join("provider"))?;
    let before = listing(&prov)?;
    let (st, out, err) = s.run(&embedded_run(text(&prov)?, &["--ephemeral", "hello"]))?;
    let both = out + &err;
    let ok = !st.success() && err.contains(HOSTED) && both.contains("prompt accepted");
    assert!(ok, "{both}");
    assert_eq!(listing(&prov)?, before, "a volatile run wrote its profile");
    Ok(())
}

#[test]
fn hosted_service_serves_client_terminal_and_heartbeat() -> TestResult {
    let s = Scratch::new()?;
    let p = s.profile()?;
    let mut acp = s.command(Path::new(APP));
    acp.args(embedded("acp", text(&p)?, &[]))
        .stdin(Stdio::piped());
    acp.stdout(File::create(s.0.join("acp-out"))?);
    acp.stderr(File::create(s.0.join("acp-err"))?);
    let mut owner = acp.spawn()?;
    let ready = p.join("serve-ready.json");
    let res = wait_for(&ready).and_then(|raw| {
        let val: serde_json::Value = serde_json::from_str(&raw)?;
        assert_eq!(val["pid"].as_u64(), Some(u64::from(owner.id())));
        let (st, _, err) = s.run(&["run", "--service", text(&p)?, "hello"])?;
        assert!(st.code() == Some(2) && err.contains(NO_PROVIDER), "{err}");
        let (out, err) = s.refused_terminal(&p, &[])?;
        expect_in(&(out + &err), "Opening repository");
        runtime()?.block_on(async {
            let d = grapt_cli::ServiceDiscovery::try_new(&p, env!("CARGO_PKG_VERSION"))?;
            let (svc, lim) = (d.discover().await?, grapt_cli::CliLimits::production());
            let client = grapt_cli::ApiClient::from_discovered(&svc, lim)?;
            let mut ev = client.events().await?;
            assert_eq!(ev.next().await?.kind(), "server.connected");
            let end = tokio::time::Instant::now() + Duration::from_secs(18);
            while let Ok(next) = tokio::time::timeout_at(end, ev.next()).await {
                next?;
            }
            Ok(())
        })
    });
    if res.is_err() {
        let _ = (owner.kill(), owner.wait());
        return res;
    }
    drop(owner.stdin.take());
    let ok = bounded(owner)?.success() && !ready.exists();
    assert!(ok, "owner failed or kept ready receipt");
    Ok(())
}

#[test]
fn a_registration_without_its_ready_receipt_does_not_block_the_terminal() -> TestResult {
    let s = Scratch::new()?;
    let p = s.profile()?;
    let conf = fs::read_to_string(p.join("service.conf"))?;
    let val = |k| conf.lines().find_map(|l| l.strip_prefix(k)).ok_or(k);
    let (slot, env) = (val("slot=")?, val("environment=")?);
    let (pid, ver) = (std::process::id(), env!("CARGO_PKG_VERSION"));
    let reg = format!("secode-service/registration/1\nslot={slot}\ninstance=crashed-owner\nenvironment={env}\ngeneration=1\npid={pid}\nendpoint=http://127.0.0.1:9\nversion={ver}\nregistered_at=1\n");
    fs::write(p.join("registration"), reg)?;
    let (_, err) = s.refused_terminal(&p, &[])?;
    assert!(!err.contains("ready receipt is absent"), "{err}");
    Ok(())
}

#[test]
fn terminal_setup_tui_and_connection_commands_use_one_executable() -> TestResult {
    let s = Scratch::new()?;
    let (acc, prof) = (s.0.join("account"), s.0.join("profile"));
    fs::create_dir(&acc)?;
    let (p, a, r) = (text(&prof)?, text(&acc)?, text(&s.0)?);
    let (st, out, err) = s.run_bin("grapt", &["code", "--profile", p, "--setup", a, r])?;
    let ok = st.code() == Some(2) && err.contains("account input") && err.contains("is missing");
    assert!(ok && !prof.exists(), "{out}{err}");
    fs::create_dir(&prof)?;
    let mut args = vec!["tui", "--service", p];
    args.extend(["--session", "ses_000000000001", "--prompt", ""]);
    let (st, out, err) = s.run_bin("grapt", &args)?;
    let ok = st.code() == Some(1) && err.contains("startup prompt must be nonempty");
    assert!(ok, "{out}{err}");
    fs::remove_dir_all(&prof)?;
    let p2 = s.profile()?;
    fs::remove_file(p2.join("database.sqlite3"))?;
    let (_, out, err) = s.run_bin("grapt", &["auth", "status", "--profile", text(&p2)?])?;
    expect_in(&(out + &err), "No providers connected");
    assert!(!is_hosted(&p2)? && !p2.join("database.sqlite3").exists());
    Ok(())
}

const REPLIES: &str = include_str!("app/launcher_env_replies.json");

#[test]
fn launcher_env_falls_back_to_scrubbed_child_service_and_terminal_after_stream_cut() -> TestResult {
    let fx: BTreeMap<String, provider_wire::WireReply> = serde_json::from_str(REPLIES)?;
    let platform = if cfg!(windows) { "windows" } else { "unix" };
    let rt = runtime()?;
    let a = ("STATEENGINE_OWNER_HUMAN_ID", "human_test");
    let b = ("SECODE_STATEENGINE_ROOT", "/tmp/fake");
    let env = [a, b, ("SECODE_SESSION_ID", "ses_test")];
    // Cut after the shell result and an incomplete second call. Replaying
    // the same cut must exhaust the budget without repeating the effect.
    for (next, replays, count) in [(platform, 0, 5), ("done", 0, 2), ("done", 2, 4)] {
        let s = Scratch::new()?;
        let root = s.0.join("wire");
        let mut script = vec![fx[platform].clone()];
        script[0].wait_for_terminal = Some(root.join("database.sqlite3-wal"));
        script.extend(vec![fx[&format!("{platform}_replay")].clone(); replays]);
        let ep = rt.block_on(Endpoint::bind(script, fx[next].clone()))?;
        let dir = wire_profile(&root, &ep.base, None, true)?;
        let (d, repo, mut cmd) = (text(&dir)?, s.0.join("repo"), s.command(Path::new(APP)));
        fs::create_dir(&repo)?;
        let bypass = ["--dangerously-bypass-permissions", "--jsonl", "check env"];
        cmd.current_dir(&repo).envs(env);
        cmd.args(embedded_run(d, &bypass));
        let (st, o, e) = s.finish(cmd)?;
        let runs = fs::read_to_string(repo.join("executions.txt"))?;
        assert_eq!(runs.trim(), "once");
        let reqs: Vec<_> = ep.requests.try_iter().collect();
        assert_eq!(reqs.len(), count, "{o}{e}");
        let bad = ["human_test", "/tmp/fake", "ses_test", "LEAK"];
        for (n, (_, body)) in reqs[1..].iter().enumerate() {
            let items = body["input"].as_array().ok_or("input")?;
            assert!(items.iter().all(|i| i["call_id"] != "partial"));
            let mut results = items.iter().filter(|i| i["type"] == "function_call_output");
            let item = results.next().ok_or("result")?;
            assert!(item["call_id"] == "c1" && results.clone().count() == n);
            let notice = |r: &serde_json::Value| r["output"].to_string().contains("Not run again");
            assert!(results.all(|r| r["call_id"] != "c1" && notice(r)));
            let text = item["output"].as_str().ok_or("out")?;
            assert!(text.contains("ENV_OK=::") && !bad.iter().any(|n| text.contains(n)));
        }
        if next == platform {
            assert!(!st.success(), "{o}{e}");
            expect_in(&(o + &e), "ProviderFailure { class: Transport }");
            continue;
        }
        assert!(st.success() && o.contains("scrubbed-ok"), "{o}{e}");
        assert!(!is_hosted(&dir)?);
        let args = embedded_run(d, &["--ephemeral", "hi"]);
        let (st, o, e) = s.run_with(APP.as_ref(), &args, &env)?;
        assert!(st.success() && o.contains("scrubbed-ok"), "{o}{e}");
        assert!(!e.contains(HOSTED), "{e}");
    }
    let s = Scratch::new()?;
    let run = |args: &[&str]| s.run_with(Path::new(APP), args, &env);
    let prof = s.profile()?;
    let p = text(&prof)?;
    let (st, o, e) = run(&["serve", "--service", p, "--port", "0"])?;
    assert!(!st.success(), "{o}{e}");
    expect_in(&e, "service startup refused");
    let (o, e) = s.refused_terminal(&prof, &env)?;
    expect_in(&(o + &e), "Opening repository");
    assert!(!prof.join("serve-ready.json").exists() && !is_hosted(&prof)?);
    assert!(run(&embedded("acp", p, &[]))?.0.success() && !prof.join("serve-ready.json").exists());
    assert!(serde_json::from_str::<serde_json::Value>(&run(&["doctor", "--json"])?.1).is_ok());
    assert!(run(&["memory", "list", "--service", p])?.0.success());
    let (_, o, e) = run(&["auth", "status", "--profile", p])?;
    expect_in(&(o + &e), "No providers connected");
    Ok(())
}

/// While one window's sandboxed command holds a missing `.grapt`, a second
/// window finds no repository profile to trust; the user's own still asks.
#[cfg(target_os = "linux")]
#[test]
fn a_second_window_never_asks_to_trust_a_sandbox_placeholder() -> TestResult {
    let fx: BTreeMap<String, provider_wire::WireReply> = serde_json::from_str(REPLIES)?;
    let call = fx["hold"].clone();
    let (rt, s) = (runtime()?, Scratch::new()?);
    let ep = rt.block_on(Endpoint::bind([call], fx["done"].clone()))?;
    let dir = wire_profile(&s.0.join("wire"), &ep.base, None, true)?;
    let repo = s.0.join("repo");
    fs::create_dir(&repo)?;
    let mut first = s.command(Path::new(APP));
    let args = ["--dangerously-bypass-permissions", "hold"];
    let run = embedded_run(text(&dir)?, &args);
    first.args(run).current_dir(&repo);
    first.stdout(Stdio::null()).stderr(Stdio::null());
    let mut first = first.spawn()?;
    while !repo.join("running").exists() && first.try_wait()?.is_none() {
        std::thread::sleep(POLL);
    }
    let shown = repo.join(".grapt").is_dir();
    let second = s.run(&["code", text(&repo)?]);
    let memory = s.run(&["memory", "list", "--project", text(&repo)?, "--json"]);
    fs::write(repo.join("release"), "")?;
    assert!(bounded(first)?.success() && shown, "nothing was held");
    let (_, out, err) = second?;
    let quiet = !(out + &err).contains("repository profile") && !err.contains("ignoring");
    assert!(quiet, "{err}");
    let (_, out, err) = memory?;
    let memory = out + &err;
    assert!(!memory.contains(text(&repo.join(".grapt"))?), "{memory}");
    assert!(!repo.join(".grapt").exists() && !repo.join("AGENTS.md").exists());
    fs::create_dir(repo.join(".grapt"))?;
    let (_, _, err) = s.run(&["code", text(&repo)?])?;
    expect_in(&err, "repository profile is not trusted");
    Ok(())
}

fn provider_profile(root: &Path) -> TestResult<PathBuf> {
    fs::create_dir(root)?;
    let args = ["init", "--quiet", text(root)?];
    assert!(Command::new("git").args(args).status()?.success());
    let raw = include_str!("app/provider_profile.json");
    for (k, v) in serde_json::from_str::<BTreeMap<String, String>>(raw)? {
        fs::write(root.join(k), v)?;
    }
    Ok(root.to_path_buf())
}

fn wire_profile(root: &Path, base: &str, family: Option<&str>, cred: bool) -> TestResult<PathBuf> {
    let dir = provider_profile(root)?;
    if cred {
        let p = dir.join("basic.credential");
        fs::write(&p, "grapt:0123456789abcdef0123456789abcdef")?;
        #[cfg(unix)]
        fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    }
    let cp = dir.join("grapt.jsonc");
    let mut cfg: serde_json::Value = serde_json::from_slice(&fs::read(&cp)?)?;
    if let Some(f) = family {
        cfg["provider"]["protocol_family"] = f.into();
    }
    cfg["provider"]["endpoint"] = format!("{base}/v1").into();
    fs::write(cp, serde_json::to_vec(&cfg)?)?;
    Ok(dir)
}

fn listing(root: &Path) -> TestResult<Vec<(PathBuf, u64)>> {
    let (mut found, mut pending) = (Vec::new(), vec![root.to_path_buf()]);
    while let Some(dir) = pending.pop() {
        for e in fs::read_dir(dir)? {
            let e = e?;
            if e.file_name() != ".git" {
                let m = e.metadata()?;
                if m.is_dir() {
                    pending.push(e.path());
                }
                found.push((e.path(), m.len()));
            }
        }
    }
    found.sort();
    Ok(found)
}

fn wait_for(path: &Path) -> TestResult<String> {
    for _ in 0..2400 {
        let ok = fs::read_to_string(path).ok();
        if let Some(raw) = ok.filter(|s| serde_json::from_str::<serde_json::Value>(s).is_ok()) {
            return Ok(raw);
        }
        std::thread::sleep(POLL);
    }
    Err(format!("{} never appeared", path.display()).into())
}

#[cfg(target_os = "linux")]
#[test]
fn run_stateengine_autostart_and_direct_atlas() -> TestResult {
    let s = Scratch::new()?;
    let driver =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/stateengine-native/auto_mcp.py");
    let mut cmd = s.command(Path::new("python3"));
    cmd.args(["-E", "-B"]).arg(driver).arg(APP);
    let (status, out, err) = s.finish(cmd)?;
    assert!(status.success(), "{out}{err}");
    Ok(())
}
