//! The public embedded host, driven the way an interface process drives it.
//! Each scenario runs in its own child process: the log destination is
//! process-wide, and the child's environment names only temporary homes.
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use grapt_product::embed::{self, EmbedError, EmbedMode, EmbeddedHost};

#[path = "support/provider_profile.rs"]
mod provider_profile;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const SCENARIO: &str = "GRAPT_EMBED_TEST_SCENARIO";
const READY: Duration = Duration::from_secs(60);
const STOP: Duration = Duration::from_secs(30);

#[test]
fn profile_host_serves_in_process_and_over_loopback_then_releases_the_profile() -> TestResult {
    scenario(
        "profile_host_serves_in_process_and_over_loopback_then_releases_the_profile",
        |base| {
            let root = base.join("profile");
            let host = start_profile(base, &root)?;
            assert_eq!(health_in_process(&host)?, 200);
            let ready = std::fs::read_to_string(root.join("serve-ready.json"))?;
            assert!(
                ready.contains(host.endpoint()),
                "ready receipt names another endpoint"
            );
            let published = std::fs::read_to_string(root.join("basic.credential"))?;
            let credential = host.credential();
            assert_eq!(
                published.trim(),
                format!("{}:{}", credential.username(), credential.secret())
            );
            assert!(health_over_loopback(&host)?.starts_with("HTTP/1.1 200"));
            let second = embed::start(EmbedMode::Profile { root: root.clone() }, READY);
            assert!(
                matches!(second, Err(EmbedError::Contended(_))),
                "{second:?}"
            );
            let endpoint = host.endpoint().to_owned();
            host.shutdown(STOP)?;
            assert!(
                !root.join("serve-ready.json").exists(),
                "ready receipt survived shutdown"
            );
            let address = endpoint.trim_start_matches("http://").parse()?;
            assert!(TcpStream::connect_timeout(&address, Duration::from_secs(2)).is_err());
            let log = std::fs::read_to_string(base.join("server.log"))?;
            assert!(
                log.contains("service lifetime=embedded-owned-unlimited"),
                "{log}"
            );
            reopen(&root)
        },
    )
}

#[test]
fn a_retained_service_clone_is_refused_after_shutdown() -> TestResult {
    scenario(
        "a_retained_service_clone_is_refused_after_shutdown",
        |base| {
            let root = base.join("profile");
            let host = start_profile(base, &root)?;
            let retained = host.service().clone();
            let authorization = authorization(&host);
            host.shutdown(STOP)?;
            // Health answers 200 whenever the composition is alive, so only a
            // closed ingress answers 503 here.
            let request = http::Request::get("/api/health")
                .header("authorization", authorization)
                .body(bytes::Bytes::new())?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let status = runtime
                .block_on(retained.call_local(request))
                .status()
                .as_u16();
            assert_eq!(status, 503, "a retained clone reached the released profile");
            reopen(&root)
        },
    )
}

#[test]
fn dropping_the_host_releases_the_profile() -> TestResult {
    scenario("dropping_the_host_releases_the_profile", |base| {
        let root = base.join("profile");
        drop(start_profile(base, &root)?);
        assert!(
            !root.join("serve-ready.json").exists(),
            "ready receipt survived drop"
        );
        reopen(&root)
    })
}

#[test]
fn approval_refusals_keep_their_typed_cause() {
    use std::error::Error;
    let Err(error) = embed::approve(Path::new("."), "{\"canonical\":") else {
        panic!("a malformed approval installed a root");
    };
    assert!(matches!(error, EmbedError::Refused(_)));
    assert_eq!(error.to_string(), "profile approval is malformed");
    assert!(Error::source(&error).is_some_and(|cause| cause
        .downcast_ref::<grapt_platform::profile_configuration::ProfileApprovalError>()
        .is_some()));
}

#[test]
fn a_refusal_after_election_releases_the_profile() -> TestResult {
    scenario("a_refusal_after_election_releases_the_profile", |base| {
        let root = base.join("profile");
        start_profile(base, &root)?.shutdown(STOP)?;
        let config = root.join("service.conf");
        let valid = std::fs::read(&config)?;
        std::fs::write(&config, "not a service configuration\n")?;
        let refused = embed::start(EmbedMode::Profile { root: root.clone() }, READY);
        assert!(
            matches!(refused, Err(EmbedError::Refused(_))),
            "{refused:?}"
        );
        assert!(
            !root.join("serve-ready.json").exists(),
            "a refused start published readiness"
        );
        std::fs::write(&config, valid)?;
        reopen(&root)
    })
}

#[test]
fn ephemeral_host_serves_in_process_and_leaves_no_profile_state() -> TestResult {
    scenario(
        "ephemeral_host_serves_in_process_and_leaves_no_profile_state",
        |base| {
            let profile = base.join("provider");
            std::fs::create_dir(&profile)?;
            let git = std::process::Command::new("git")
                .args(["init", "--quiet"])
                .arg(&profile)
                .status()?;
            assert!(git.success(), "fixture repository initialization failed");
            std::fs::write(profile.join("service.conf"), "slot=product\ninstance=instance-a\nenvironment=internal-alpha\nversion=0.1.0\nserve_window_ms=1000\nprovider_mode=production\nprovider_connect_ms=10000\nprovider_response_head_ms=60000\nprovider_active_attempts=4\n")?;
            std::fs::write(profile.join("provider.credential"), "provider-placeholder")?;
            std::fs::write(
                profile.join("grapt.jsonc"),
                r#"{"store":{"authority":"open-ready"},"product":{"build":"build-a"},"provider":{"id":"openai","model":"gpt-5.6","base_model":"gpt-5.6","family":"gpt-5","route":"responses","account":"account-a","credential_version":"credential-v1","policy_version":"df0-policy-v1","variants":[]}}"#,
            )?;
            provider_profile::configure(&profile, ([127, 0, 0, 1], 1).into())?;
            let before = listing(&profile)?;
            let mode = EmbedMode::Ephemeral {
                provider_profile: profile.clone(),
            };
            let refused = embed::start(mode.clone(), READY);
            assert!(matches!(refused, Err(EmbedError::Log)), "{refused:?}");
            grapt_product::install_log_file(std::fs::File::create(base.join("ephemeral.log"))?)?;
            let host = embed::start(mode, READY)?;
            assert_eq!(health_in_process(&host)?, 200);
            host.shutdown(STOP)?;
            assert_eq!(
                listing(&profile)?,
                before,
                "ephemeral host changed its profile"
            );
            Ok(())
        },
    )
}

fn start_profile(base: &Path, root: &Path) -> TestResult<EmbeddedHost> {
    grapt_product::install_log_file(std::fs::File::create(base.join("server.log"))?)?;
    Ok(embed::start(
        EmbedMode::Profile {
            root: root.to_path_buf(),
        },
        READY,
    )?)
}

/// The election, registration and ready receipt were released: the profile
/// opens again in this process.
fn reopen(root: &Path) -> TestResult {
    embed::start(
        EmbedMode::Profile {
            root: root.to_path_buf(),
        },
        READY,
    )?
    .shutdown(STOP)?;
    Ok(())
}

fn health_in_process(host: &EmbeddedHost) -> TestResult<u16> {
    let request = http::Request::get("/api/health")
        .header("authorization", authorization(host))
        .body(bytes::Bytes::new())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(runtime
        .block_on(host.service().call_local(request))
        .status()
        .as_u16())
}

fn health_over_loopback(host: &EmbeddedHost) -> TestResult<String> {
    let address = host.endpoint().trim_start_matches("http://");
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(stream, "GET /api/health HTTP/1.1\r\nHost: {address}\r\nAuthorization: {}\r\nConnection: close\r\n\r\n", authorization(host))?;
    let mut response = String::new();
    stream.take(64 * 1024).read_to_string(&mut response)?;
    Ok(response)
}

fn authorization(host: &EmbeddedHost) -> String {
    let credential = host.credential();
    let pair = format!("{}:{}", credential.username(), credential.secret());
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(pair)
    )
}

fn listing(root: &Path) -> TestResult<Vec<PathBuf>> {
    let mut names: Vec<_> = std::fs::read_dir(root)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()?;
    names.sort();
    Ok(names)
}

/// In the child, run `body`; in the parent, run the child in a temporary
/// directory and require that it passed with nothing written to stderr and
/// nothing the host logs on stdout.
fn scenario(test: &str, body: fn(&Path) -> TestResult) -> TestResult {
    if let Some(base) = std::env::var_os(SCENARIO) {
        return body(Path::new(&base));
    }
    let base = tempfile::Builder::new().prefix("grapt-embed-").tempdir()?;
    let path = base.path();
    let home = path.join("home");
    let config = path.join("config");
    let data = path.join("data");
    for directory in [&home, &config, &data] {
        std::fs::create_dir(directory)?;
    }
    let output = grapt_service::launcher_environment::command(std::env::current_exe()?)
        .args(["--exact", test, "--test-threads=1"])
        .current_dir(path)
        .env(SCENARIO, path)
        .env("GRAPT_TEST_HOME", &home)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("GRAPT_CONFIG_DIR", &config)
        .env("XDG_CONFIG_HOME", &config)
        .env("APPDATA", &config)
        .env("XDG_DATA_HOME", &data)
        .env("LOCALAPPDATA", &data)
        .env_remove("GRAPT_CONFIG")
        .env_remove("GRAPT_CONFIG_CONTENT")
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "embedded scenario failed:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("1 passed"),
        "embedded scenario did not run:\n{stdout}"
    );
    assert!(stderr.is_empty(), "the child wrote to stderr:\n{stderr}");
    assert!(
        !stdout.contains("service lifetime=") && !stdout.contains('\u{1e}'),
        "host wrote to stdout:\n{stdout}"
    );
    Ok(())
}
