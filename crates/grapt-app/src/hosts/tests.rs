use std::{future::Future, path::Path, sync::Arc, task::Poll, time::Duration};

use grapt_product::embed::{self, EmbedMode};

use super::{Hosts, STOP_ALLOWANCE};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const READY: Duration = Duration::from_secs(60);
const SCENARIO: &str = "GRAPT_APP_HOSTS_SCENARIO";
const NAME: &str = "hosts::tests::a_start_its_caller_abandoned_is_still_stopped_by_the_drain";

#[test]
fn a_start_its_caller_abandoned_is_still_stopped_by_the_drain() -> TestResult {
    scenario(NAME, |base| {
        let (profile, hosts) = (base.join("profile"), Arc::new(Hosts::default()));
        let rt = tokio::runtime::Builder::new_current_thread().build()?;
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let root = profile.clone();
        let mut start = Box::pin(hosts.start(move || {
            let _ = gate.recv();
            embed::start(EmbedMode::Profile { root }, READY)
        }));
        let poll = std::future::poll_fn(|cx| Poll::Ready(start.as_mut().poll(cx).is_pending()));
        let pending = rt.block_on(poll);
        assert!(pending, "the start answered before it was abandoned");
        drop((start, rt));
        release.send(())?;
        assert_eq!(hosts.drain()?, 1, "the abandoned host was never stopped");
        let t = embed::start(EmbedMode::Profile { root: profile }, READY)?;
        t.shutdown(STOP_ALLOWANCE)?;
        Ok(())
    })
}

pub(crate) fn scenario(test: &str, body: fn(&Path) -> TestResult) -> TestResult {
    if let Some(base) = std::env::var_os(SCENARIO) {
        let root = Path::new(&base);
        grapt_product::install_log_file(std::fs::File::create(root.join("server.log"))?)?;
        return body(root);
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!("grapt-app-hosts-{}-{id}", std::process::id()));
    let mut cmd = grapt_service::launcher_environment::command(std::env::current_exe()?);
    cmd.args(["--exact", test, "--test-threads=1"])
        .current_dir(&base)
        .env(SCENARIO, &base);
    for (dir, unix, windows) in [
        ("home", "HOME", "USERPROFILE"),
        ("config", "XDG_CONFIG_HOME", "APPDATA"),
        ("data", "XDG_DATA_HOME", "LOCALAPPDATA"),
    ] {
        let path = base.join(dir);
        std::fs::create_dir_all(&path)?;
        cmd.env(unix, &path).env(windows, &path);
    }
    cmd.env_remove("GRAPT_CONFIG")
        .env_remove("GRAPT_CONFIG_CONTENT");
    let output = cmd.output();
    let _ = std::fs::remove_dir_all(&base);
    let out = output?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "scenario failed:\n{stdout}\n{stderr}");
    assert!(stdout.contains("1 passed"), "{stdout}");
    Ok(())
}

#[test]
fn only_a_stop_past_its_allowance_marks_a_host_detached() {
    let hosts = Hosts::default();
    assert!(hosts.stopped(Ok(())).is_ok() && !hosts.detached());
    let timeout = embed::EmbedError::StopTimeout(STOP_ALLOWANCE);
    assert!(hosts.stopped(Err(timeout)).is_err() && hosts.detached());
}
