use std::path::Path;
use std::sync::Arc;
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
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()?;
            let root = profile.clone();
            let start = hosts.start(move || embed::start(EmbedMode::Profile { root }, READY));
            // Polled once, so its thread is running, then dropped unanswered.
            let abandoned =
                runtime.block_on(async { tokio::time::timeout(Duration::ZERO, start).await });
            assert!(
                abandoned.is_err(),
                "the start answered before it was abandoned"
            );
            drop(runtime);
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
