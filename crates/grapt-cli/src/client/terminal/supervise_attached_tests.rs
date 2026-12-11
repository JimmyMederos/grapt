use std::io::{Read, Write};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdout, Command};

use super::supervise_attached;
use crate::{ExitClass, HostFailure};

const FIXTURE_ENV: &str = "GRAPT_SUPERVISE_ATTACHED_FIXTURE";
const READY: &[u8] = b"SUPERVISE_ATTACHED_READY";
const SETTLED: &[u8] = b"SUPERVISE_ATTACHED_EOF";

#[test]
#[ignore = "private child process fixture; only supervise_attached tests invoke it"]
fn supervise_attached_child_fixture() -> Result<(), String> {
    let mode = std::env::var(FIXTURE_ENV).map_err(|_| "fixture env absent")?;
    println!("{}", std::str::from_utf8(READY).map_err(|e| e.to_string())?);
    std::io::stdout().flush().map_err(|e| e.to_string())?;
    let count = std::io::stdin()
        .lock()
        .read(&mut [0; 1])
        .map_err(|e| e.to_string())?;
    assert_eq!(count, 0, "fixture expected only EOF");
    println!(
        "{}",
        std::str::from_utf8(SETTLED).map_err(|e| e.to_string())?
    );
    std::io::stdout().flush().map_err(|e| e.to_string())?;
    if mode == "fail" {
        std::process::exit(3);
    }
    Ok(())
}

async fn spawn_fixture(mode: &str, piped_stdin: bool) -> Result<(Child, ChildStdout), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "client::terminal::supervise_attached_tests::supervise_attached_child_fixture",
            "--ignored",
            "--nocapture",
        ])
        .env(FIXTURE_ENV, mode)
        .stdin(if piped_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().ok_or("fixture stdout absent")?;
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while buf.len() < 2_048 {
            let mut chunk = [0; 128];
            let n = stdout.read(&mut chunk).await.map_err(|e| e.to_string())?;
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(READY.len()).any(|w| w == READY) {
                return Ok::<(), String>(());
            }
            if n == 0 {
                break;
            }
        }
        Err("fixture readiness absent".into())
    })
    .await
    .map_err(|_| "fixture readiness timed out")??;
    Ok((child, stdout))
}

async fn read_settled(stdout: &mut ChildStdout) -> Result<bool, String> {
    let mut bytes = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(2),
        stdout.take(2_049).read_to_end(&mut bytes),
    )
    .await
    .map_err(|_| "fixture stdout timed out")?
    .map_err(|e| e.to_string())?;
    Ok(bytes.windows(SETTLED.len()).any(|w| w == SETTLED))
}

#[tokio::test]
async fn supervise_attached_drains_cleanly_on_normal_and_nonzero_tui_exit() -> Result<(), String> {
    for code in [0u8, 7u8] {
        let (child, mut stdout) = spawn_fixture("ok", true).await?;
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            supervise_attached(child, async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(code)
            }),
        )
        .await
        .map_err(|_| "supervise_attached hung waiting for child drain")?
        .map_err(|e| e.to_string())?;
        assert_eq!(outcome, code);
        assert!(read_settled(&mut stdout).await?, "child never observed EOF");
    }
    Ok(())
}

#[tokio::test]
async fn supervise_attached_drains_child_on_attached_error_and_nonzero_drain() -> Result<(), String>
{
    let (child, mut stdout) = spawn_fixture("ok", true).await?;
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        supervise_attached(child, async {
            Err(HostFailure {
                class: ExitClass::Refused,
                message: "attached interface refused".to_owned(),
            })
        }),
    )
    .await
    .map_err(|_| "supervise_attached hung on attached error")?
    .err()
    .ok_or("expected attached failure")?;
    assert_eq!(err.exit_class(), ExitClass::Refused);
    assert!(err.to_string().contains("attached interface refused"));
    assert!(read_settled(&mut stdout).await?, "child never observed EOF");

    let (failing, mut fail_out) = spawn_fixture("fail", true).await?;
    let drain_err = tokio::time::timeout(
        Duration::from_secs(5),
        supervise_attached(failing, async { Ok(0) }),
    )
    .await
    .map_err(|_| "supervise_attached hung on failing product drain")?
    .err()
    .ok_or("expected drain failure")?;
    assert!(drain_err.to_string().contains("product drain failed"));
    assert!(
        read_settled(&mut fail_out).await?,
        "failing child never observed EOF"
    );
    Ok(())
}

#[tokio::test]
async fn supervise_attached_reaps_without_starting_tui_when_control_pipe_is_absent(
) -> Result<(), String> {
    let (child, _stdout) = spawn_fixture("ok", false).await?;
    let started = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&started);
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        supervise_attached(child, async move {
            seen.store(true, Ordering::SeqCst);
            Ok(0)
        }),
    )
    .await
    .map_err(|_| "supervise_attached hung when control pipe absent")?
    .err()
    .ok_or("expected missing control pipe error")?;
    assert!(err
        .to_string()
        .contains("owned product control pipe is absent"));
    assert!(
        !started.load(Ordering::SeqCst),
        "TUI ran despite missing control pipe"
    );
    Ok(())
}
