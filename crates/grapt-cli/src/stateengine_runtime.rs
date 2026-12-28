//! Opening the interface ensures one shared StateEngine host is running.
//!
//! `se up --json` owns single-instance custody through StateEngine's own
//! runtime lock: a second caller attaches to the running host instead of
//! starting another. This module only finds the command, runs it once per
//! process with bounded time and output, and reports what happened. Every
//! failure is non-fatal: the interface opens either way.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::OnceCell;

/// Set to any value to keep Grapt from starting StateEngine.
pub const DISABLE_VARIABLE: &str = "GRAPT_DISABLE_STATEENGINE_AUTOSTART";
/// Set to `1` to start StateEngine from a debug or test build.
pub const ENABLE_VARIABLE: &str = "GRAPT_STATEENGINE_AUTOSTART";

const START_ALLOWANCE: Duration = Duration::from_secs(5);
/// How long a timed-out `se up` has to die once it is killed.
const REAP_ALLOWANCE: Duration = Duration::from_secs(2);
/// How long to wait for stdout/stderr EOF after `se up` has already exited,
/// in case a detached daemon inherited the pipes.
const PIPE_GRACE: Duration = Duration::from_millis(200);
const STDOUT_BYTES: usize = 64 * 1024;
const STDERR_BYTES: usize = 4 * 1024;
const READY_SCHEMA: &str = "se.runtime-start/v1";

/// What starting the shared StateEngine host came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateEngineRuntimeStatus {
    /// The host this binary started or attached to is running.
    Ready(ReadyRuntime),
    /// No host was started; the interface runs without one.
    Unavailable(Unavailable),
    /// Automatic start is off for this process.
    Disabled(DisabledBy),
}

/// A running host as `se up --json` reported it. StateEngine reports a host
/// it started and one that was already running identically, so this does not
/// claim to know which it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyRuntime {
    pub binary: ResolvedBinary,
    pub pid: u32,
    pub generation: u64,
    pub endpoint: String,
}

/// The StateEngine command that was run, and where it was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBinary {
    pub path: PathBuf,
    pub source: BinarySource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinarySource {
    /// The attested payload of this Grapt installation.
    Bundled,
    /// A regular, singly linked `se` beside this binary.
    Sibling,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisabledBy {
    /// `GRAPT_DISABLE_STATEENGINE_AUTOSTART` is set.
    Variable,
    /// Debug and test builds never start a host unless they opt in.
    DevelopmentBuild,
}

/// Why no host is running for this interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unavailable {
    /// Neither a bundled nor a sibling StateEngine command exists. A `se`
    /// elsewhere on `PATH` is never run on its own.
    NotInstalled,
    /// This installation declares a StateEngine payload it cannot resolve.
    BundledUnresolved(String),
    /// The command could not be started.
    Spawn {
        binary: ResolvedBinary,
        kind: std::io::ErrorKind,
    },
    /// The command did not finish within the allowance and was stopped. A
    /// host it had already handed off may still come up.
    TimedOut { binary: ResolvedBinary },
    /// The command exited unsuccessfully.
    Failed {
        binary: ResolvedBinary,
        code: Option<i32>,
        stderr: String,
    },
    /// The command succeeded but did not report a running host.
    Unrecognized {
        binary: ResolvedBinary,
        detail: String,
    },
}

impl StateEngineRuntimeStatus {
    /// A one-line notice worth showing after the interface closes: only a
    /// start that was attempted and failed. Absent and disabled are silent.
    pub fn notice(&self) -> Option<String> {
        match self {
            Self::Ready(_) | Self::Disabled(_) | Self::Unavailable(Unavailable::NotInstalled) => {
                None
            }
            Self::Unavailable(_) => Some(format!("grapt: {self}")),
        }
    }
}

impl fmt::Display for StateEngineRuntimeStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ready(ready) => write!(
                f,
                "StateEngine is running (PID {}, generation {}, endpoint {}) from {}",
                ready.pid, ready.generation, ready.endpoint, ready.binary
            ),
            Self::Disabled(DisabledBy::Variable) => {
                write!(f, "StateEngine start is disabled by {DISABLE_VARIABLE}")
            }
            Self::Disabled(DisabledBy::DevelopmentBuild) => write!(
                f,
                "StateEngine start is off in development builds; set {ENABLE_VARIABLE}=1 to enable it"
            ),
            Self::Unavailable(reason) => write!(f, "{reason}"),
        }
    }
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInstalled => write!(
                f,
                "StateEngine is not installed with this grapt; reinstall grapt to restore its bundled `se`, or place a regular executable `se` in the same directory as the grapt binary (a `se` on PATH is never run)"
            ),
            Self::BundledUnresolved(error) => write!(
                f,
                "the bundled StateEngine cannot be resolved: {error}; reinstall grapt"
            ),
            Self::Spawn { binary, kind } => write!(
                f,
                "StateEngine could not start from {binary}: {kind:?}; run `se up` to see why"
            ),
            Self::TimedOut { binary } => write!(
                f,
                "StateEngine from {binary} did not report readiness within {}s and may still be starting; run `se status` to check",
                START_ALLOWANCE.as_secs()
            ),
            Self::Failed {
                binary,
                code,
                stderr,
            } => {
                let code = code.map_or_else(|| "a signal".to_owned(), |code| code.to_string());
                write!(f, "StateEngine from {binary} exited with {code}")?;
                if let Some(line) = stderr.lines().find(|line| !line.trim().is_empty()) {
                    write!(f, ": {}", line.trim())?;
                }
                write!(f, "; run `se up` to see why")
            }
            Self::Unrecognized { binary, detail } => write!(
                f,
                "StateEngine from {binary} did not report a running host ({detail}); run `se status` to check"
            ),
        }
    }
}

impl fmt::Display for ResolvedBinary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let source = match self.source {
            BinarySource::Bundled => "bundled",
            BinarySource::Sibling => "beside grapt",
        };
        write!(f, "{} ({source})", self.path.display())
    }
}

/// Whether this process may start a host, from its own environment.
fn policy(variable: impl Fn(&str) -> Option<OsString>, development: bool) -> Option<DisabledBy> {
    if variable(DISABLE_VARIABLE).is_some() {
        return Some(DisabledBy::Variable);
    }
    if development && variable(ENABLE_VARIABLE).as_deref() != Some(OsStr::new("1")) {
        return Some(DisabledBy::DevelopmentBuild);
    }
    None
}

fn command_name() -> &'static str {
    if cfg!(windows) {
        "se.exe"
    } else {
        "se"
    }
}

/// Sibling discovery has no release manifest. Neither the entry nor its
/// containing directory may be replaceable by another unprivileged user.
fn sibling(current_exe: &Path) -> Option<PathBuf> {
    let parent = current_exe.parent()?;
    let directory = std::fs::symlink_metadata(parent).ok()?;
    if !directory.is_dir() {
        return None;
    }
    let candidate = parent.join(command_name());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // An anonymous pipe is created under our effective uid. Query its
        // descriptor without writing a probe into an untrusted directory.
        let (reader, _writer) = std::io::pipe().ok()?;
        let uid = rustix::fs::fstat(&reader).ok()?.st_uid;
        let trusted = |metadata: &std::fs::Metadata| {
            (metadata.uid() == 0 || metadata.uid() == uid) && metadata.mode() & 0o022 == 0
        };
        if !trusted(&directory) || !trusted(&std::fs::symlink_metadata(&candidate).ok()?) {
            return None;
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if directory.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
    }
    executable(candidate)
}

fn executable(candidate: PathBuf) -> Option<PathBuf> {
    let metadata = std::fs::symlink_metadata(&candidate).ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        (metadata.nlink() == 1 && metadata.permissions().mode() & 0o111 != 0).then_some(candidate)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
        let file = std::fs::File::open(&candidate).ok()?;
        let information = winapi_util::file::information(&file).ok()?;
        (information.number_of_links() == 1).then_some(candidate)
    }
}

/// A resolved command, holding the installation's shared guard (if any) so
/// prune cannot retire a bundled payload while it runs.
#[derive(Debug)]
pub struct Resolved {
    pub binary: ResolvedBinary,
    #[cfg(any(target_os = "linux", windows))]
    _guard: Option<grapt_service::installation::PrefixGuard>,
}

/// Bundled payload, then a sibling. Opening the interface never runs whatever
/// `se` a `PATH` entry happens to name: only this installation's own.
pub(crate) fn resolve(current_exe: &Path) -> Result<Option<Resolved>, Unavailable> {
    #[cfg(any(target_os = "linux", windows))]
    match crate::installation::installed_stateengine(current_exe) {
        Ok(Some((path, guard))) => {
            return Ok(Some(Resolved {
                binary: ResolvedBinary {
                    path: executable(path).ok_or_else(|| {
                        Unavailable::BundledUnresolved(
                            "the entry must be a regular, singly linked executable".into(),
                        )
                    })?,
                    source: BinarySource::Bundled,
                },
                _guard: guard,
            }))
        }
        Ok(None) => {}
        Err(error) => return Err(Unavailable::BundledUnresolved(error.to_string())),
    }
    Ok(sibling(current_exe).map(|path| Resolved {
        binary: ResolvedBinary {
            path,
            source: BinarySource::Sibling,
        },
        #[cfg(any(target_os = "linux", windows))]
        _guard: None,
    }))
}

/// Resolve on the durable service's blocking configuration path. The host
/// must retain the returned lease for the lifetime of its MCP registry.
pub fn mcp_binary() -> Option<Resolved> {
    let launch = Launch::current();
    if launch.disabled.is_some() || grapt_service::launcher_environment::require_unbound().is_err()
    {
        return None;
    }
    resolve(&launch.current_exe?).ok()?
}

/// Shared services cannot inherit the launcher's seat. Suppress the unseated
/// default in such a child, leaving verified Session bindings in control.
pub(crate) fn prepare_service(command: &mut std::process::Command) {
    grapt_service::launcher_environment::scrub(command);
    if grapt_service::launcher_environment::require_unbound().is_err() {
        command.env(DISABLE_VARIABLE, "1");
    }
}

#[derive(Default)]
struct BoundedCapture {
    bytes: Vec<u8>,
    truncated: bool,
}

type SharedCapture = std::sync::Arc<std::sync::Mutex<BoundedCapture>>;

/// Read at most `cap` bytes into `capture`, then drain the rest so the writer
/// never blocks or hits `EPIPE` even if the start outlives its allowance.
fn spawn_drain(
    reader: Option<impl AsyncRead + Unpin + Send + 'static>,
    cap: usize,
) -> (SharedCapture, tokio::task::JoinHandle<()>) {
    let capture = SharedCapture::default();
    let sink = std::sync::Arc::clone(&capture);
    let handle = tokio::spawn(async move {
        let Some(mut reader) = reader else {
            return;
        };
        let mut chunk = [0u8; 4096];
        while let Ok(read) = reader.read(&mut chunk).await {
            if read == 0 {
                break;
            }
            if let Ok(mut guard) = sink.lock() {
                if guard.bytes.len() < cap {
                    let room = cap - guard.bytes.len();
                    let take = read.min(room);
                    guard.bytes.extend_from_slice(&chunk[..take]);
                    if take < read || guard.bytes.len() >= cap {
                        guard.truncated = true;
                    }
                } else {
                    guard.truncated = true;
                }
            }
        }
    });
    (capture, handle)
}

fn take_capture(capture: &SharedCapture) -> (Vec<u8>, bool) {
    capture
        .lock()
        .map(|guard| (guard.bytes.clone(), guard.truncated))
        .unwrap_or_default()
}

/// Run `<se> up --json` once, bounded in time and output. Holds `resolved`
/// (including any bundled `PrefixGuard`) until `se up` has exited and been
/// reaped; one that outlives its allowance is killed, never left running.
///
/// `se up` only brings the shared host up; it acts for no seat. Every process
/// on the machine converges on that one host, so it must never start under
/// the identity of whichever seat happened to open an interface first: the
/// launching seat's `STATEENGINE_*` variables are scrubbed here, unlike the
/// seat's own queries, which keep them.
async fn up(resolved: Resolved, allowance: Duration) -> StateEngineRuntimeStatus {
    let binary = resolved.binary.clone();
    let mut child = match tokio::process::Command::from(
        grapt_service::launcher_environment::command(&binary.path),
    )
    .args(["up", "--json"])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true)
    .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return StateEngineRuntimeStatus::Unavailable(Unavailable::Spawn {
                binary,
                kind: error.kind(),
            })
        }
    };
    let (stdout_buf, mut stdout_task) = spawn_drain(child.stdout.take(), STDOUT_BYTES);
    let (stderr_buf, mut stderr_task) = spawn_drain(child.stderr.take(), STDERR_BYTES);
    let Ok(status) = tokio::time::timeout(allowance, child.wait()).await else {
        // Nothing is left running on this process's behalf: kill and reap
        // `se up`, then release the bundled PrefixGuard it held. A host it had
        // already handed off keeps StateEngine's own runtime lock.
        let _ = child.start_kill();
        let _ = tokio::time::timeout(REAP_ALLOWANCE, child.wait()).await;
        stdout_task.abort();
        stderr_task.abort();
        drop(child);
        drop(resolved);
        return StateEngineRuntimeStatus::Unavailable(Unavailable::TimedOut { binary });
    };
    // Give readers a brief grace window to reach EOF; if a detached daemon
    // inherited stdout/stderr, stop waiting and parse what `se up` wrote.
    if tokio::time::timeout(PIPE_GRACE, async {
        let _ = tokio::join!(&mut stdout_task, &mut stderr_task);
    })
    .await
    .is_err()
    {
        stdout_task.abort();
        stderr_task.abort();
    }
    drop(resolved);
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            return StateEngineRuntimeStatus::Unavailable(Unavailable::Unrecognized {
                binary,
                detail: format!("its exit status is unreadable: {:?}", error.kind()),
            })
        }
    };
    let (stdout, stdout_truncated) = take_capture(&stdout_buf);
    let (stderr, _) = take_capture(&stderr_buf);
    if !status.success() {
        return StateEngineRuntimeStatus::Unavailable(Unavailable::Failed {
            binary,
            code: status.code(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        });
    }
    ready(binary, &stdout, stdout_truncated)
}

fn ready(binary: ResolvedBinary, stdout: &[u8], truncated: bool) -> StateEngineRuntimeStatus {
    let unrecognized = |detail: &str| {
        StateEngineRuntimeStatus::Unavailable(Unavailable::Unrecognized {
            binary: binary.clone(),
            detail: detail.to_owned(),
        })
    };
    if truncated || stdout.len() >= STDOUT_BYTES {
        return unrecognized("its report exceeds the output bound");
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(stdout) else {
        return unrecognized("its report is not JSON");
    };
    if value.get("schema").and_then(|schema| schema.as_str()) != Some(READY_SCHEMA) {
        return unrecognized("its report has an unknown schema");
    }
    if value.get("state").and_then(|state| state.as_str()) != Some("running") {
        return unrecognized("its report does not say running");
    }
    let pid = value
        .get("process")
        .and_then(|process| process.get("pid"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok());
    let generation = value.get("generation").and_then(serde_json::Value::as_u64);
    let endpoint = value.get("endpoint").and_then(|endpoint| endpoint.as_str());
    match (pid, generation, endpoint) {
        (Some(pid), Some(generation), Some(endpoint)) => {
            StateEngineRuntimeStatus::Ready(ReadyRuntime {
                pid,
                generation,
                endpoint: endpoint.to_owned(),
                binary,
            })
        }
        _ => unrecognized("its report lacks the host process, generation, or endpoint"),
    }
}

/// What one ensure needs from its process, so tests can supply their own.
struct Launch {
    disabled: Option<DisabledBy>,
    current_exe: Option<PathBuf>,
    allowance: Duration,
}

impl Launch {
    fn current() -> Self {
        Self {
            disabled: policy(|name| std::env::var_os(name), cfg!(debug_assertions)),
            current_exe: std::env::current_exe().ok(),
            allowance: START_ALLOWANCE,
        }
    }
}

async fn start_host(launch: Launch) -> StateEngineRuntimeStatus {
    if let Some(disabled) = launch.disabled {
        return StateEngineRuntimeStatus::Disabled(disabled);
    }
    let Some(current_exe) = launch.current_exe else {
        return StateEngineRuntimeStatus::Unavailable(Unavailable::NotInstalled);
    };
    // Installation discovery reads files: keep it off the async workers.
    let resolved = tokio::task::spawn_blocking(move || resolve(&current_exe)).await;
    let resolved = match resolved {
        Ok(Ok(Some(resolved))) => resolved,
        Ok(Ok(None)) => return StateEngineRuntimeStatus::Unavailable(Unavailable::NotInstalled),
        Ok(Err(reason)) => return StateEngineRuntimeStatus::Unavailable(reason),
        Err(_) => {
            return StateEngineRuntimeStatus::Unavailable(Unavailable::BundledUnresolved(
                "installation discovery stopped unexpectedly".to_owned(),
            ))
        }
    };
    up(resolved, launch.allowance).await
}

/// Converge every caller sharing `cell` on one start.
async fn converge(
    cell: &OnceCell<StateEngineRuntimeStatus>,
    launch: Launch,
) -> StateEngineRuntimeStatus {
    cell.get_or_init(|| start_host(launch)).await.clone()
}

static STATUS: OnceCell<StateEngineRuntimeStatus> = OnceCell::const_new();

/// Ensure the shared host is running. Every caller in this process shares one
/// `se up`; StateEngine's runtime lock makes every process share one host.
pub async fn ensure_running() -> StateEngineRuntimeStatus {
    converge(&STATUS, Launch::current()).await
}

/// The StateEngine command this installation would run, found without
/// running anything: for an interface querying a host already started.
pub async fn located_binary() -> Option<ResolvedBinary> {
    let launch = Launch::current();
    if launch.disabled.is_some() {
        return None;
    }
    let current_exe = launch.current_exe?;
    // Installation discovery reads files: keep it off the async workers.
    match tokio::task::spawn_blocking(move || resolve(&current_exe)).await {
        Ok(Ok(Some(resolved))) => Some(resolved.binary),
        Ok(Ok(None) | Err(_)) | Err(_) => None,
    }
}

/// A start running beside the interface it was begun for.
#[derive(Debug)]
pub struct Autostart(tokio::task::JoinHandle<StateEngineRuntimeStatus>);

impl Autostart {
    /// Begin ensuring the host without delaying the interface. Callers begin
    /// only once the profile they open is trusted: this runs a program.
    pub fn begin() -> Self {
        Self(tokio::spawn(ensure_running()))
    }

    /// Join the bounded start before runtime teardown so even a short command
    /// retains the installation lease through child exit and reaping.
    pub async fn finish(self) {
        if let Ok(status) = self.0.await {
            if let Some(notice) = status.notice() {
                crate::bounded_stderr::write_line_within(
                    notice,
                    crate::bounded_stderr::EXIT_NOTICE_BOUND,
                )
                .await;
            }
        }
    }
}

mod query;
pub use query::{query, query_with_stdin, QueryError, INPUT_BYTES};

#[cfg(test)]
mod tests;
