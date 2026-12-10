//! The one executable, run as a user runs it: helpers and `serve` before the
//! command line, and every service a command starts hosted in its own
//! process, which a second client still attaches to over loopback.
#[path = "app/autonomous.rs"]
mod autonomous;

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[path = "app/diagnostics.rs"]
mod diagnostics;
#[path = "../../grapt-runtime/tests/support/provider_wire.rs"]
mod provider_wire;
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
        for name in "HOME XDG_CONFIG_HOME APPDATA LOCALAPPDATA USERPROFILE".split(' ') {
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
        let read = std::fs::read_to_string;
        Ok((status, read(out)?, read(err)?))
    }

    /// This executable under `name` in the scratch directory.
    fn link(&self, name: &str) -> TestResult<PathBuf> {
        let link = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let link = self.0.join(link);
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

    /// `grapt code` on a fresh repository with `profile`, whose settings the
    /// interface refuses once it runs and before it takes the terminal, so
    /// the test never owns the console it runs in.
    fn refused_terminal(&self, profile: &Path) -> TestResult<Command> {
        std::fs::write(profile.join("tui.json"), "not settings")?;
        let repository = self.0.join("repository");
        std::fs::create_dir(&repository)?;
        let mut terminal = self.command(&self.link("grapt")?);
        terminal.args(["code", "--profile"]).arg(profile);
        terminal.arg(repository);
        Ok(terminal)
    }
}

fn server_log(profile: &Path) -> TestResult<String> {
    Ok(std::fs::read_to_string(profile.join("logs/server.log"))?)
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

/// A runtime for the loopback wire a test serves or reads.
fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all().build()
}

fn text(path: &Path) -> TestResult<&str> {
    path.to_str().ok_or_else(|| "non-Unicode test path".into())
}

/// Assert that `haystack` contains `needle`, showing all of `haystack` if not.
fn expect_in(haystack: &str, needle: &str) {
    assert!(haystack.contains(needle), "no {needle:?} in: {haystack}");
}

/// Assert that `haystack` lacks `needle`, explaining why it must.
fn expect_not_in(haystack: &str, needle: &str, why: &str) {
    assert!(!haystack.contains(needle), "{why}: {haystack}");
}

/// `run --embedded` against `service`, hosted by this executable, then `rest`.
fn embedded_run<'a>(service: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    let mut arguments = vec!["run", "--embedded", "--service", service, "--product", APP];
    arguments.extend_from_slice(rest);
    arguments
}

#[test]
fn helpers_and_serve_run_before_the_command_line() -> TestResult {
    let scratch = Scratch::new()?;
    let (status, stdout, _) = scratch.run(&["--external-host-capabilities"])?;
    assert!(status.success());
    expect_in(&stdout, "\"external_host\":true");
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
    expect_in(&(stdout + &stderr), "grapt.product.launch.v1");
    let (status, stdout, stderr) = scratch.run(&["serve", "--help"])?;
    assert!(status.success(), "{stderr}");
    expect_in(&stdout, "serve --service <root> --port 0");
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
        let name = entry?.file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".grapt-init-"), "{name}");
    }
    Ok(())
}

#[test]
fn cold_and_volatile_runs_are_served_in_process() -> TestResult {
    let scratch = Scratch::new()?;
    let profile = scratch.profile()?;
    let (status, _, stderr) = scratch.run(&embedded_run(text(&profile)?, &["hello"]))?;
    // The hosted service answered: the profile has no provider yet.
    assert_eq!(status.code(), Some(2), "{stderr}");
    expect_in(&stderr, NO_PROVIDER);
    expect_in(&server_log(&profile)?, HOSTED);

    let provider = provider_profile(&scratch.0.join("provider"))?;
    let before = listing(&provider)?;
    let volatile = embedded_run(text(&provider)?, &["--ephemeral", "hello"]);
    let (status, stdout, stderr) = scratch.run(&volatile)?;
    // The prompt reached the hosted service, whose provider is unreachable.
    assert!(!status.success());
    expect_in(&format!("{stdout}{stderr}"), "prompt accepted");
    expect_in(&stderr, HOSTED);
    let after = listing(&provider)?;
    assert_eq!(after, before, "a volatile run wrote its profile");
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
        expect_in(&stderr, NO_PROVIDER);
        Ok(())
    })
}

#[test]
fn a_second_terminal_attaches_in_process_without_a_terminal_binary() -> TestResult {
    let scratch = Scratch::new()?;
    let profile = scratch.profile()?;
    let terminal = scratch.refused_terminal(&profile)?;
    hosting(&scratch, &profile, || {
        let (status, stdout, stderr) = scratch.finish(terminal)?;
        expect_in(&format!("{stdout}{stderr}"), "Opening repository");
        expect_in(&stderr, "Invalid native TUI settings");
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
    let (status, _, stderr) = scratch.finish(scratch.refused_terminal(&profile)?)?;
    let why = "the terminal refused the recoverable profile";
    expect_not_in(&stderr, "ready receipt is absent", why);
    expect_in(&stderr, "Invalid native TUI settings");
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
    setup.args(["code", "--profile", text(&profile)?]);
    setup.args(["--setup", text(&account)?, text(&scratch.0)?]);
    let (status, stdout, stderr) = scratch.finish(setup)?;
    // The empty account is refused by the setup this executable ran.
    assert_eq!(status.code(), Some(2), "{stdout}{stderr}");
    expect_in(&stderr, "account input");
    expect_in(&stderr, "is missing");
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
    tui.args(["tui", "--service", text(&profile)?]);
    tui.args(["--session", "ses_000000000001", "--prompt", ""]);
    let (status, stdout, stderr) = scratch.finish(tui)?;
    // The interface's own launch check refuses the empty prompt, before it
    // takes the terminal: the interface ran here, with no grapt-tui beside it.
    assert_eq!(status.code(), Some(1), "{stdout}{stderr}");
    expect_in(&stderr, "startup prompt must be nonempty");
    Ok(())
}

/// Longer than the service's 15 s idle heartbeat on an event stream.
const PAST_ONE_HEARTBEAT: Duration = Duration::from_secs(18);

#[test]
fn an_idle_event_stream_reads_through_the_service_heartbeat() -> TestResult {
    let scratch = Scratch::new()?;
    let profile = scratch.profile()?;
    hosting(&scratch, &profile, || {
        runtime()?.block_on(async {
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
    expect_in(&(stdout + &stderr), "No providers connected");
    let why = "a connection command hosted a full service";
    expect_not_in(&server_log(&profile)?, HOSTED, why);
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
    let files: BTreeMap<String, String> =
        serde_json::from_str(include_str!("app/provider_profile.json"))?;
    for (name, contents) in files {
        std::fs::write(root.join(name), contents)?;
    }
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
