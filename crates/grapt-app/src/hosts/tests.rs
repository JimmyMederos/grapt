use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use grapt_product::embed::{self, EmbedMode};

use super::{Hosts, STOP_ALLOWANCE};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const READY: Duration = Duration::from_secs(60);
/// Set in the child that runs one scenario, to its scratch directory.
const SCENARIO: &str = "GRAPT_APP_HOSTS_SCENARIO";

#[test]
fn a_start_its_caller_abandoned_is_still_stopped_by_the_drain() -> TestResult {
    scenario(
        "hosts::tests::a_start_its_caller_abandoned_is_still_stopped_by_the_drain",
        |base| {
            grapt_product::install_log_file(std::fs::File::create(base.join("server.log"))?)?;
            let profile = base.join("profile");
            let hosts = Arc::new(Hosts::default());
            let runtime = tokio::runtime::Builder::new_current_thread().build()?;
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let root = profile.clone();
            let mut start = Box::pin(hosts.start(move || {
                // Held until the caller has abandoned this start.
                let _released = gate.recv();
                embed::start(EmbedMode::Profile { root }, READY)
            }));
            // Polled exactly once, so its thread runs, then dropped unanswered.
            let polled = runtime.block_on(std::future::poll_fn(|context| {
                Poll::Ready(start.as_mut().poll(context).is_pending())
            }));
            assert!(polled, "the start answered before it was abandoned");
            drop(start);
            drop(runtime);
            release.send(())?;
            assert_eq!(hosts.drain()?, 1, "the abandoned host was never stopped");
            // Its profile was released: another host takes it.
            embed::start(EmbedMode::Profile { root: profile }, READY)?.shutdown(STOP_ALLOWANCE)?;
            Ok(())
        },
    )
}

/// Run `body` in a child of this test binary whose home and configuration
/// are a scratch directory, since a host reads both.
fn scenario(test: &str, body: fn(&Path) -> TestResult) -> TestResult {
    if let Some(base) = std::env::var_os(SCENARIO) {
        return body(Path::new(&base));
    }
    let base = std::env::temp_dir().join(format!("grapt-app-hosts-{}", std::process::id()));
    let (home, config, data) = (base.join("home"), base.join("config"), base.join("data"));
    for directory in [&home, &config, &data] {
        std::fs::create_dir_all(directory)?;
    }
    let output = grapt_service::launcher_environment::command(std::env::current_exe()?)
        .args(["--exact", test, "--test-threads=1"])
        .current_dir(&base)
        .env(SCENARIO, &base)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config)
        .env("APPDATA", &config)
        .env("XDG_DATA_HOME", &data)
        .env("LOCALAPPDATA", &data)
        .env_remove("GRAPT_CONFIG")
        .env_remove("GRAPT_CONFIG_CONTENT")
        .output();
    let _cleanup = std::fs::remove_dir_all(&base);
    let output = output?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "scenario failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("1 passed"),
        "scenario did not run:\n{stdout}"
    );
    Ok(())
}

#[test]
fn only_a_stop_past_its_allowance_marks_a_host_detached() {
    let hosts = Hosts::default();
    assert!(hosts.stopped(Ok(())).is_ok());
    assert!(!hosts.detached(), "a clean stop marked a host detached");
    let timed_out = hosts.stopped(Err(embed::EmbedError::StopTimeout(STOP_ALLOWANCE)));
    assert!(timed_out.is_err());
    assert!(
        hosts.detached(),
        "a stop past its allowance went unrecorded"
    );
}
