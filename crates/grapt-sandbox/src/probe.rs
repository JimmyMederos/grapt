//! Exercise the installed helper with a fixed, network-free command.
use crate::plan::Plan;
#[cfg(target_os = "linux")]
use crate::posix::Pending;
#[cfg(windows)]
use crate::windows::Pending;
use grapt_types::{IdAuthority, Secret};
use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(5);

/// Run on a blocking thread. The authenticated start receipt witnesses native
/// containment; zero exit also requires successful private scratch cleanup.
pub fn run(binary: &Path, workspace: &Path, plan: &Plan, ids: &dyn IdAuthority) -> io::Result<()> {
    let runtime = tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
    let mut helper = Command::new(binary);
    helper
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    let (line, environment) = {
        use std::os::unix::process::CommandExt;
        helper.current_dir(workspace).process_group(0);
        (
            "exit 0".to_owned(),
            vec![("PATH", std::ffi::OsString::from("/usr/bin:/bin"))],
        )
    };
    #[cfg(windows)]
    let (line, environment) = {
        let system = std::env::var("SystemRoot").map_err(io::Error::other)?;
        if system.contains(['"', '%', '\r', '\n']) || !Path::new(&system).is_absolute() {
            return Err(io::Error::other("invalid SystemRoot"));
        }
        let environment: Vec<_> = crate::windows::broker_environment().collect();
        helper
            .current_dir(crate::windows::broker_directory(binary).map_err(io::Error::other)?)
            .envs(environment.iter().map(|(key, value)| (key, value)));
        (
            format!("\"{system}\\System32\\cmd.exe\" /D /C exit /b 0"),
            environment,
        )
    };
    let pending = Pending::prepare(
        plan,
        line,
        workspace.to_owned(),
        environment
            .iter()
            .map(|(key, value)| (std::ffi::OsStr::new(key), value.as_os_str())),
        &[],
        5_000,
        || {
            // The client authority mints a fresh 128-bit hex instance. Keep
            // all its bits in the first 16 bytes used by Unix socket names.
            // Both transports authenticate the spawned PID independently.
            let id = ids.mint();
            let instance = u128::from_str_radix(id.as_str().get(..32)?, 16).ok()?;
            let mut name = [0; 32];
            name[..16].copy_from_slice(&instance.to_le_bytes());
            Some(Secret::new(name))
        },
    )
    .map_err(io::Error::other)?;
    let mut child = helper.args(pending.arguments()).spawn()?;
    let receipt = runtime.block_on(pending.finish(child.id()));
    let exit = wait(&mut child);
    #[cfg(target_os = "linux")]
    runtime
        .block_on(crate::posix::settle(plan, BOUND))
        .map_err(io::Error::other)?;
    receipt.map_err(io::Error::other)?;
    exit
}

fn wait(child: &mut Child) -> io::Result<()> {
    let deadline = tokio::time::Instant::now() + BOUND;
    let failure = loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(io::Error::other(format!("sandbox helper {status}"))),
            Ok(None) if tokio::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => break io::Error::other("sandbox helper exit timed out"),
            Err(error) => break error,
        }
    };
    let killed = child.kill();
    child.wait()?;
    killed?;
    Err(failure)
}
