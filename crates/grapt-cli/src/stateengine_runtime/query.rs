//! One bounded `se … --json` read or command against the shared host.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use super::{spawn_drain, take_capture, PIPE_GRACE, STDERR_BYTES};

/// How much a status report may print before it is refused as unbounded.
const REPORT_BYTES: usize = 1024 * 1024;

/// Why an `se` query produced no report.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QueryError {
    #[error("StateEngine could not start: {0:?}")]
    Spawn(std::io::ErrorKind),
    #[error("StateEngine did not answer within {}s", .0.as_secs())]
    TimedOut(Duration),
    #[error("StateEngine exited with {}{}", code.map_or_else(|| "a signal".to_owned(), |code| code.to_string()), first_line(stderr))]
    Failed { code: Option<i32>, stderr: String },
    #[error("StateEngine's report exceeds {} bytes", REPORT_BYTES)]
    Unbounded,
    #[error("StateEngine's report is not JSON")]
    Malformed,
}

fn first_line(stderr: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(String::new, |line| format!(": {line}"))
}

/// Run `<binary> <arguments>` as the owner, without the caller's seat
/// identity, with null stdin and bounded output and time, and decode its JSON
/// report. A query that outlives `allowance` is stopped.
pub async fn query(
    binary: &Path,
    arguments: &[&str],
    allowance: Duration,
) -> Result<serde_json::Value, QueryError> {
    let mut child =
        tokio::process::Command::from(grapt_service::launcher_environment::command(binary))
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| QueryError::Spawn(error.kind()))?;
    let (stdout, mut stdout_task) = spawn_drain(child.stdout.take(), REPORT_BYTES);
    let (stderr, mut stderr_task) = spawn_drain(child.stderr.take(), STDERR_BYTES);
    let status = match tokio::time::timeout(allowance, child.wait()).await {
        Ok(status) => status.map_err(|error| QueryError::Spawn(error.kind()))?,
        Err(_) => {
            stdout_task.abort();
            stderr_task.abort();
            return Err(QueryError::TimedOut(allowance));
        }
    };
    if tokio::time::timeout(PIPE_GRACE, async {
        let _ = tokio::join!(&mut stdout_task, &mut stderr_task);
    })
    .await
    .is_err()
    {
        stdout_task.abort();
        stderr_task.abort();
    }
    let (report, truncated) = take_capture(&stdout);
    if !status.success() {
        let (stderr, _) = take_capture(&stderr);
        return Err(QueryError::Failed {
            code: status.code(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        });
    }
    if truncated {
        return Err(QueryError::Unbounded);
    }
    serde_json::from_slice(&report).map_err(|_| QueryError::Malformed)
}
