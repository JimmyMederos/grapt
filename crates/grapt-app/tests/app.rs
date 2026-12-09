//! The one executable, run as a user runs it: helpers and `serve` before the
//! command line, and every service a command starts hosted in its own
//! process, which a second client still attaches to over loopback.
#[path = "app/autonomous.rs"]
mod autonomous;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[path = "app/diagnostics.rs"]
mod diagnostics;
#[path = "app/service_tier.rs"]
mod service_tier;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const APP: &str = env!("CARGO_BIN_EXE_grapt");
/// How long one command may take before the test calls it hung.
const COMMAND_BOUND: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(50);
/// The lifetime only an in-process host records.
const HOSTED: &str = "service lifetime=embedded-owned-unlimited";
const NO_PROVIDER: &str = "no provider is connected to this profile yet";

static SCRATCH: AtomicUsize = AtomicUsize::new(0);

/// A directory beside the build, removed when dropped. Its `home` stands in
/// for the user's, so no real profile or configuration is read.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> TestResult<Self> {
        let sequence = SCRATCH.fetch_add(1, Ordering::SeqCst);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("grapt-app-{}-{sequence}", std::process::id()));
        std::fs::create_dir_all(root.join("home"))?;
        Ok(Self(root))
    }

    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        let home = self.0.join("home");
        for name in [
            "HOME",
            "XDG_CONFIG_HOME",
            "APPDATA",
            "LOCALAPPDATA",
            "USERPROFILE",
        ] {
            command.env(name, &home);
        }
        for (name, _) in std::env::vars_os() {
            if grapt_service::launcher_environment::is_launcher_identity(&name) {
                command.env_remove(name);
            }
        }
        command.current_dir(&self.0).stdin(Stdio::null());
        command
    }

    /// Run `arguments` to completion: its status, stdout and stderr.
    fn run(&self, arguments: &[&str]) -> TestResult<(ExitStatus, String, String)> {
        let mut command = self.command(Path::new(APP));
        command.args(arguments);
        self.finish(command)
    }

    fn finish(&self, mut command: Command) -> TestResult<(ExitStatus, String, String)> {
        let sequence = SCRATCH.fetch_add(1, Ordering::SeqCst);
        let out = self.0.join(format!("stdout-{sequence}"));
        let err = self.0.join(format!("stderr-{sequence}"));
        command
            .stdout(File::create(&out)?)
            .stderr(File::create(&err)?);
        let status = bounded(command.spawn()?)?;
        Ok((
            status,
            std::fs::read_to_string(out)?,
            std::fs::read_to_string(err)?,
        ))
    }

    /// This executable under `name` in the scratch directory.
    fn link(&self, name: &str) -> TestResult<PathBuf> {
        let link = self
            .0
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        if !link.exists() && std::fs::hard_link(APP, &link).is_err() {
            std::fs::copy(APP, &link)?;
        }
        Ok(link)
    }

    /// A durable profile, created by this executable under the server's name.
    fn profile(&self) -> TestResult<PathBuf> {
        let alias = self.link("grapt-server")?;
        let profile = self.0.join("profile");
        let mut init = self.command(&alias);
        init.arg("init-profile").arg("--service").arg(&profile);
        let (status, stdout, stderr) = self.finish(init)?;
        assert!(status.success(), "init-profile failed: {stdout}{stderr}");
        Ok(profile)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

/// `child`'s status, killing it once it outlives the bound.
fn bounded(mut child: Child) -> TestResult<ExitStatus> {
    for _ in 0..(COMMAND_BOUND.as_millis() / POLL.as_millis()) {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        std::thread::sleep(POLL);
    }
    child.kill()?;
    child.wait()?;
    Err("command exceeded its bound and was killed".into())
}

fn text(path: &Path) -> TestResult<&str> {
    path.to_str().ok_or_else(|| "non-Unicode test path".into())
}

#[test]
fn helpers_and_serve_run_before_the_command_line() -> TestResult {
    let scratch = Scratch::new()?;
    let (status, stdout, _) = scratch.run(&["--external-host-capabilities"])?;
    assert!(status.success());
    assert!(stdout.contains("\"external_host\":true"), "{stdout}");
    let mut clipboard = scratch.command(Path::new(APP));
    clipboard
        .arg("--clipboard-read-image")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY");
    let (status, _, stderr) = scratch.finish(clipboard)?;
    // The helper answers with or without a clipboard; the command line
    // would refuse an unknown option instead.
    assert!(matches!(status.code(), Some(0 | 1)), "{status}: {stderr}");
    assert!(!stderr.contains("grapt:"), "{stderr}");
    // A server verb reaches the product under this executable's own name:
    // its refusal is the product's launch receipt, not a command line usage.
    let (status, stdout, stderr) = scratch.run(&["serve-service"])?;
    assert!(!status.success());
    assert!(
        stdout.contains("grapt.product.launch.v1"),
        "{stdout}{stderr}"
    );
    let (status, stdout, stderr) = scratch.run(&["serve", "--help"])?;
    assert!(status.success(), "{stderr}");
    assert!(
        stdout.contains("serve --service <root> --port 0"),
        "{stdout}"
    );
    Ok(())
}

#[test]
fn init_profile_help_and_staging_cleanup() -> TestResult {
    let scratch = Scratch::new()?;
    let (status, stdout, _) = scratch.run(&["--help"])?;
    assert!(status.success() && stdout.contains("init-profile"));
    let (status, stdout, stderr) = scratch.run(&["init-profile", "--help"])?;
    assert!(status.success(), "{stdout}{stderr}");
    assert!(stdout.starts_with("usage: grapt init-profile") && stderr.is_empty());
    let profile = scratch.profile()?;
    let (status, _, _) = scratch.run(&["init-profile", "--service", text(&profile)?])?;
    assert!(!status.success());
    assert!(profile.join("database.sqlite3").is_file());
    for entry in std::fs::read_dir(&scratch.0)? {
        assert!(!entry?
            .file_name()
            .to_string_lossy()
            .starts_with(".grapt-init-"));
    }
    Ok(())
}

#[test]
fn cold_and_volatile_runs_are_served_in_process() -> TestResult {
    let scratch = Scratch::new()?;
    let profile = scratch.profile()?;
    let service = text(&profile)?;
    let run = [
        "run",
        "--embedded",
        "--service",
        service,
        "--product",
        APP,
        "hello",
    ];
    let (status, _, stderr) = scratch.run(&run)?;
    // The hosted service answered: the profile has no provider yet.
    assert_eq!(status.code(), Some(2), "{stderr}");
    assert!(stderr.contains(NO_PROVIDER), "{stderr}");
    let log = std::fs::read_to_string(profile.join("logs").join("server.log"))?;
    assert!(log.contains(HOSTED), "{log}");

    let provider = provider_profile(&scratch.0.join("provider"))?;
    let before = listing(&provider)?;
    let service = text(&provider)?;
    let volatile = [
        "run",
        "--embedded",
        "--ephemeral",
        "--service",
        service,
        "--product",
        APP,
        "hello",
    ];
    let (status, stdout, stderr) = scratch.run(&volatile)?;
    let output = format!("{stdout}{stderr}");
    // The prompt reached the hosted service, whose provider is unreachable.
    assert!(!status.success());
    assert!(output.contains("prompt accepted"), "{output}");
    assert!(stderr.contains(HOSTED), "{stderr}");
    assert_eq!(
        listing(&provider)?,
        before,
        "a volatile run wrote its profile"
    );
    Ok(())
}

#[test]
fn a_second_client_attaches_over_loopback_while_a_command_hosts_the_service() -> TestResult {
    let scratch = Scratch::new()?;
    let profile = scratch.profile()?;
    let service = text(&profile)?;
    hosting(&scratch, &profile, || {
        let (status, _, stderr) = scratch.run(&["run", "--service", service, "hello"])?;
        assert_eq!(status.code(), Some(2), "{stderr}");
        assert!(stderr.contains(NO_PROVIDER), "{stderr}");
        Ok(())
    })
}

#[test]
fn a_second_terminal_attaches_in_process_without_a_terminal_binary() -> TestResult {
    let scratch = Scratch::new()?;
    let profile = scratch.profile()?;
    // The interface refuses these settings before it takes the terminal, so
    // the test never owns the console it runs in.
    std::fs::write(profile.join("tui.json"), "not settings")?;
    let grapt = scratch.link("grapt")?;
    let repository = scratch.0.join("repository");
    std::fs::create_dir(&repository)?;
    hosting(&scratch, &profile, || {
        let mut terminal = scratch.command(&grapt);
        terminal
            .args(["code", "--profile"])
            .arg(&profile)
            .arg(&repository);
        let (status, stdout, stderr) = scratch.finish(terminal)?;
        assert!(stdout.contains("Opening repository"), "{stdout}{stderr}");
        assert!(
            stderr.contains("Invalid native TUI settings"),
            "the interface did not run in this process: {stderr}"
        );
        assert_eq!(status.code(), Some(1), "{stderr}");
        Ok(())
    })
}

/// An owner killed after retiring its ready receipt and before releasing its
/// registration leaves only the registration: the terminal starts a host,
/// whose election recovers the profile, instead of refusing it.
#[test]
fn a_registration_without_its_ready_receipt_does_not_block_the_terminal() -> TestResult {
    let scratch = Scratch::new()?;
    let profile = scratch.profile()?;
    // The interface refuses these settings once it runs, before it takes the
    // terminal, so the test never owns the console it runs in.
    std::fs::write(profile.join("tui.json"), "not settings")?;
    let conf = std::fs::read_to_string(profile.join("service.conf"))?;
    let field = |key: &str| {
        conf.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .ok_or(format!("service.conf has no {key}"))
    };
    let registration = format!(
        "secode-service/registration/1\nslot={}\ninstance=crashed-owner\nenvironment={}\ngeneration=1\npid={}\nendpoint=http://127.0.0.1:9\nversion={}\nregistered_at=1\n",
        field("slot")?,
        field("environment")?,
        std::process::id(),
        env!("CARGO_PKG_VERSION"),
    );
    std::fs::write(profile.join("registration"), registration)?;
    let repository = scratch.0.join("repository");
    std::fs::create_dir(&repository)?;
    let mut terminal = scratch.command(&scratch.link("grapt")?);
    terminal
        .args(["code", "--profile"])
        .arg(&profile)
        .arg(&repository);
    let (status, stdout, stderr) = scratch.finish(terminal)?;
    assert!(
        !stderr.contains("ready receipt is absent"),
        "the terminal refused the recoverable profile: {stderr}"
    );
    assert!(
        stderr.contains("Invalid native TUI settings"),
        "the interface did not run: {stdout}{stderr}"
    );
    assert_eq!(status.code(), Some(1), "{stderr}");
    Ok(())
}

#[test]
fn terminal_setup_runs_this_executable_without_a_server_binary() -> TestResult {
    let scratch = Scratch::new()?;
    let grapt = scratch.link("grapt")?;
    let account = scratch.0.join("account");
    std::fs::create_dir(&account)?;
    let profile = scratch.0.join("profile");
    let mut setup = scratch.command(&grapt);
    setup
        .args(["code", "--profile"])
        .arg(&profile)
        .arg("--setup")
        .arg(&account)
        .arg(&scratch.0);
    let (status, stdout, stderr) = scratch.finish(setup)?;
    // The empty account is refused by the setup this executable ran.
    assert_eq!(status.code(), Some(2), "{stdout}{stderr}");
    assert!(
        stderr.contains("account input") && stderr.contains("is missing"),
        "setup did not run in this executable: {stderr}"
    );
    assert!(!profile.exists(), "a refused setup left a profile");
    Ok(())
}

#[test]
fn tui_opens_the_interface_in_this_executable_without_a_terminal_binary() -> TestResult {
    let scratch = Scratch::new()?;
    let grapt = scratch.link("grapt")?;
    let profile = scratch.0.join("profile");
    std::fs::create_dir(&profile)?;
    let mut tui = scratch.command(&grapt);
    tui.arg("tui").arg("--service").arg(&profile).args([
        "--session",
        "ses_000000000001",
        "--prompt",
        "",
    ]);
    let (status, stdout, stderr) = scratch.finish(tui)?;
    // The interface's own launch check refuses the empty prompt, before it
    // takes the terminal: the interface ran here, with no grapt-tui beside it.
    assert_eq!(status.code(), Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains("startup prompt must be nonempty"),
        "the interface did not run in this executable: {stderr}"
    );
    Ok(())
}

/// Longer than the service's 15 s idle heartbeat on an event stream.
const PAST_ONE_HEARTBEAT: Duration = Duration::from_secs(18);

#[test]
fn an_idle_event_stream_reads_through_the_service_heartbeat() -> TestResult {
    let scratch = Scratch::new()?;
    let profile = scratch.profile()?;
    hosting(&scratch, &profile, || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let discovery =
                grapt_cli::ServiceDiscovery::try_new(&profile, env!("CARGO_PKG_VERSION"))?;
            let client = grapt_cli::ApiClient::from_discovered(
                &discovery.discover().await?,
                grapt_cli::CliLimits::production(),
            )?;
            let mut events = client.events().await?;
            assert_eq!(events.next().await?.kind(), "server.connected");
            // The idle service writes its `: keepalive` comment while the
            // client reads: the stream stays open and yields no failure.
            let deadline = tokio::time::Instant::now() + PAST_ONE_HEARTBEAT;
            while let Ok(next) = tokio::time::timeout_at(deadline, events.next()).await {
                next?;
            }
            Ok(())
        })
    })
}

/// Run `attach` while an ACP command hosts `profile`'s service in its own
/// process, then end that command and check it stopped cleanly.
fn hosting(scratch: &Scratch, profile: &Path, attach: impl FnOnce() -> TestResult) -> TestResult {
    let mut acp = scratch.command(Path::new(APP));
    acp.args(["acp", "--embedded", "--service"])
        .arg(profile)
        .args(["--product", APP])
        .stdin(Stdio::piped())
        .stdout(File::create(scratch.0.join("acp-stdout"))?)
        .stderr(File::create(scratch.0.join("acp-stderr"))?);
    let mut owner = acp.spawn()?;
    let ready = profile.join("serve-ready.json");
    let attached = wait_for(&ready).and_then(|receipt| {
        let receipt: serde_json::Value = serde_json::from_str(&receipt)?;
        // The published service is this process, not a child it started.
        assert_eq!(receipt["pid"].as_u64(), Some(u64::from(owner.id())));
        attach()
    });
    if attached.is_err() {
        owner.kill()?;
        owner.wait()?;
        return attached;
    }
    drop(owner.stdin.take());
    let status = bounded(owner)?;
    let acp_stderr = std::fs::read_to_string(scratch.0.join("acp-stderr"))?;
    assert!(status.success(), "{status}: {acp_stderr}");
    assert!(!ready.exists(), "the host kept its ready receipt");
    Ok(())
}

#[test]
fn a_connection_command_leaves_its_service_to_a_product_child() -> TestResult {
    let scratch = Scratch::new()?;
    let profile = scratch.profile()?;
    std::fs::remove_file(profile.join("database.sqlite3"))?;
    // Run beside the server's name, where the product child is found.
    let mut status = scratch.command(&scratch.link("grapt")?);
    status.args(["auth", "status", "--profile", text(&profile)?]);
    let (_, stdout, stderr) = scratch.finish(status)?;
    assert!(
        stdout.contains("No providers connected"),
        "{stdout}{stderr}"
    );
    let log = std::fs::read_to_string(profile.join("logs").join("server.log"))?;
    assert!(
        !log.contains(HOSTED),
        "a connection command hosted a full service: {log}"
    );
    assert!(
        !profile.join("database.sqlite3").exists(),
        "a connection command created a Session store"
    );
    Ok(())
}

/// A volatile run's provider profile: a configured, unreachable provider.
fn provider_profile(root: &Path) -> TestResult<PathBuf> {
    std::fs::create_dir(root)?;
    let git = Command::new("git")
        .args(["init", "--quiet"])
        .arg(root)
        .status()?;
    assert!(git.success(), "fixture repository initialization failed");
    std::fs::write(
        root.join("service.conf"),
        "slot=product\ninstance=instance-a\nenvironment=internal-alpha\nversion=0.1.0\nserve_window_ms=1000\nprovider_mode=production\nprovider_connect_ms=10000\nprovider_response_head_ms=60000\nprovider_active_attempts=4\n",
    )?;
    std::fs::write(root.join("provider.credential"), "provider-placeholder")?;
    std::fs::write(
        root.join("grapt.jsonc"),
        r#"{"store":{"authority":"open-ready"},"product":{"build":"build-a"},"provider":{"id":"openai","model":"gpt-5.6","base_model":"gpt-5.6","family":"gpt-5","route":"responses","account":"account-a","credential_version":"credential-v1","policy_version":"df0-policy-v1","variants":[],"protocol_family":"openai-responses","endpoint":"http://127.0.0.1:1"}}"#,
    )?;
    std::fs::write(
        root.join("account-models.json"),
        r#"{"data":[{"id":"gpt-5.6","max_model_len":128000}]}"#,
    )?;
    Ok(root.to_path_buf())
}

/// Every path under `root` outside its repository metadata, with its size.
fn listing(root: &Path) -> TestResult<Vec<(PathBuf, u64)>> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_name() == ".git" {
                continue;
            }
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                pending.push(entry.path());
            }
            found.push((entry.path(), metadata.len()));
        }
    }
    found.sort();
    Ok(found)
}

/// `path`'s contents once it holds a whole JSON document.
fn wait_for(path: &Path) -> TestResult<String> {
    for _ in 0..(COMMAND_BOUND.as_millis() / POLL.as_millis()) {
        if let Ok(contents) = std::fs::read_to_string(path) {
            if serde_json::from_str::<serde_json::Value>(&contents).is_ok() {
                return Ok(contents);
            }
        }
        std::thread::sleep(POLL);
    }
    Err(format!("{} never appeared", path.display()).into())
}
