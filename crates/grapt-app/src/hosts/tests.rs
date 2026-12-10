use std::{future::Future, path::Path, sync::Arc, task::Poll, time::Duration};

use grapt_product::embed::{self, EmbedMode};

use super::{Hosts, STOP_ALLOWANCE};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const READY: Duration = Duration::from_secs(60);
const SCENARIO: &str = "GRAPT_APP_HOSTS_SCENARIO";

#[test]
fn a_start_its_caller_abandoned_is_still_stopped_by_the_drain() -> TestResult {
    scenario(
        "hosts::tests::a_start_its_caller_abandoned_is_still_stopped_by_the_drain",
        |base| {
            grapt_product::install_log_file(std::fs::File::create(base.join("server.log"))?)?;
            let profile = base.join("profile");
            let hosts = Arc::new(Hosts::default());
            let rt = tokio::runtime::Builder::new_current_thread().build()?;
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let root = profile.clone();
            let mut start = Box::pin(hosts.start(move || {
                let _ = gate.recv();
                embed::start(EmbedMode::Profile { root }, READY)
            }));
            let poll = std::future::poll_fn(|cx| Poll::Ready(start.as_mut().poll(cx).is_pending()));
            assert!(
                rt.block_on(poll),
                "the start answered before it was abandoned"
            );
            drop((start, rt));
            release.send(())?;
            assert_eq!(hosts.drain()?, 1, "the abandoned host was never stopped");
            embed::start(EmbedMode::Profile { root: profile }, READY)?.shutdown(STOP_ALLOWANCE)?;
            Ok(())
        },
    )
}

fn scenario(test: &str, body: fn(&Path) -> TestResult) -> TestResult {
    if let Some(base) = std::env::var_os(SCENARIO) {
        return body(Path::new(&base));
    }
    let base = std::env::temp_dir().join(format!("grapt-app-hosts-{}", std::process::id()));
    let (home, cfg, data) = (base.join("home"), base.join("config"), base.join("data"));
    for d in [&home, &cfg, &data] {
        std::fs::create_dir_all(d)?;
    }
    let mut cmd = grapt_service::launcher_environment::command(std::env::current_exe()?);
    cmd.args(["--exact", test, "--test-threads=1"])
        .current_dir(&base)
        .env(SCENARIO, &base);
    for (keys, v) in [
        ("HOME USERPROFILE", &home),
        ("XDG_CONFIG_HOME APPDATA", &cfg),
        ("XDG_DATA_HOME LOCALAPPDATA", &data),
    ] {
        for k in keys.split(' ') {
            cmd.env(k, v);
        }
    }
    cmd.env_remove("GRAPT_CONFIG")
        .env_remove("GRAPT_CONFIG_CONTENT");
    let output = cmd.output();
    let _ = std::fs::remove_dir_all(&base);
    let output = output?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "scenario failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("1 passed"), "{stdout}");
    Ok(())
}

#[test]
fn only_a_stop_past_its_allowance_marks_a_host_detached() {
    let hosts = Hosts::default();
    assert!(hosts.stopped(Ok(())).is_ok() && !hosts.detached());
    assert!(hosts
        .stopped(Err(embed::EmbedError::StopTimeout(STOP_ALLOWANCE)))
        .is_err());
    assert!(hosts.detached());
}
