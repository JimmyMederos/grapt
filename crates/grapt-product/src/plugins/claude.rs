//! Product-side Claude plugin wiring: contained Git execution (using `grapt-service`
//! launcher scrubbing and `processkit`) and repository-root discovery for catalog reads.
#[cfg(test)]
mod tests;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use grapt_extensions::claude_plugin::acquisition::{
    Acquired, AcquisitionError, GitCommandError, GitError, GitRunner, Selection,
};
pub(crate) use grapt_extensions::claude_plugin::CatalogError;
use grapt_extensions::claude_plugin::{components, hooks};
use grapt_extensions::{CatalogDocument, CatalogSources};
use grapt_plugin::claude::GitSource;
use serde_json::Value;

struct ProductGitRunner;

impl GitError for Error {
    fn unreaped(&self) -> bool {
        Error::unreaped(self)
    }
}

impl GitRunner for ProductGitRunner {
    fn run<'a>(
        &'a self,
        program: &'a OsStr,
        scratch: &'a Path,
        arguments: &'a [&'a str],
        output_bytes: usize,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, GitCommandError>> + Send + 'a>> {
        Box::pin(async move {
            run(program, scratch, arguments, output_bytes)
                .await
                .map_err(GitCommandError::new)
        })
    }
}

pub(crate) async fn acquire_git(
    scratch: PathBuf,
    source: &GitSource,
    selection: Selection,
) -> Result<Acquired, AcquisitionError> {
    grapt_extensions::claude_plugin::acquisition::git(&ProductGitRunner, scratch, source, selection)
        .await
}

fn project_root(sources: &CatalogSources) -> Result<&Path, CatalogError> {
    Ok(crate::locations::repository_root(&sources.directory)
        .map_err(CatalogError::Project)?
        .unwrap_or(&sources.directory))
}

pub(crate) fn skills(sources: &CatalogSources) -> Result<(Vec<Value>, Vec<PathBuf>), CatalogError> {
    components::skills(sources, project_root(sources)?)
}

pub(crate) fn commands(sources: &CatalogSources) -> Result<Vec<Value>, CatalogError> {
    components::commands(sources, project_root(sources)?)
}

pub(crate) fn activate_skill(
    service: &Path,
    directory: &Path,
    id: &str,
    arguments: &str,
) -> Result<Option<String>, CatalogError> {
    if !id.contains(':') {
        return Ok(None);
    }
    let sources =
        CatalogSources::discover(service, directory).map_err(CatalogError::Configuration)?;
    components::activate_skill_from_sources(&sources, project_root(&sources)?, id, arguments)
}

pub(crate) fn load_hooks(
    sources: &CatalogSources,
) -> Result<Vec<(CatalogDocument, hooks::Context)>, CatalogError> {
    hooks::load(sources, project_root(sources)?)
}

// Private Git subprocesses use the same bounded lifetime pattern as lifecycle hooks.
// The caller owns a fresh scratch directory; repository files are never checked out.
use std::ffi::{OsStr, OsString};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

const REAP: Duration = Duration::from_secs(2);

fn build_command(program: &OsStr, scratch: &Path, arguments: &[&str]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    command
        .arg(format!("--git-dir={}", scratch.display()))
        .args([
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.https.allow=always",
            "-c",
            "credential.helper=",
            "-c",
            "core.askPass=",
            "-c",
            "core.hooksPath=",
            "-c",
            "fetch.recurseSubmodules=false",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "http.followRedirects=false",
            "-c",
            "http.lowSpeedLimit=1",
            "-c",
            "http.lowSpeedTime=15",
        ])
        .args(arguments)
        .current_dir(scratch)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for name in ["PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_SYSTEM", null)
        .env("GIT_CONFIG_GLOBAL", null)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("HOME", scratch)
        .env("USERPROFILE", scratch)
        .env("XDG_CONFIG_HOME", scratch)
        .env("GIT_TEMPLATE_DIR", OsString::new());
    grapt_service::launcher_environment::scrub(command.as_std_mut());
    command
}

async fn run(
    program: &OsStr,
    scratch: &Path,
    arguments: &[&str],
    output_bytes: usize,
) -> Result<Vec<u8>, Error> {
    let command = build_command(program, scratch, arguments);
    let group = processkit::ProcessGroup::new().map_err(Error::Containment)?;
    let mut child = group.spawn(command).map_err(Error::Spawn)?;
    let stdout = child.stdout.take().ok_or(Error::MissingStdout)?;
    let stderr = child.stderr.take().ok_or(Error::MissingStderr)?;
    let collect = async {
        let wait = async {
            let status = child.wait().await.map_err(Error::Wait)?;
            group.kill_all().map_err(Error::Descendants)?;
            Ok::<_, Error>(status)
        };
        let work = async {
            let (stdout, _, status) = tokio::try_join!(
                capture(stdout, output_bytes),
                capture(stderr, 16 * 1024),
                wait
            )?;
            if !status.success() {
                return Err(Error::Unsuccessful);
            }
            Ok(stdout)
        };
        tokio::select! {
            result = work => result,
            result = monitor(scratch) => result.and(Err(Error::MonitorEnded)),
        }
    };
    let result = tokio::time::timeout(Duration::from_secs(120), collect).await;
    let killed = group.kill_all();
    let reaped = tokio::time::timeout(REAP, child.wait()).await;
    killed.map_err(Error::UnconfirmedKill)?;
    reaped
        .map_err(Error::UnconfirmedDeadline)?
        .map_err(Error::UnconfirmedWait)?;
    result.map_err(Error::Deadline)?
}

async fn capture(mut stream: impl AsyncRead + Unpin, maximum: usize) -> Result<Vec<u8>, Error> {
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let available = buffer.len().min(maximum - output.len() + 1);
        let count = stream
            .read(&mut buffer[..available])
            .await
            .map_err(Error::Read)?;
        if count == 0 {
            return Ok(output);
        }
        if count > maximum - output.len() {
            return Err(Error::OutputBound);
        }
        output.extend_from_slice(&buffer[..count]);
    }
}

async fn monitor(root: &Path) -> Result<(), Error> {
    loop {
        scratch_bound(root).await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
async fn scratch_bound(root: &Path) -> Result<(), Error> {
    let mut pending = vec![root.to_owned()];
    let mut entries = 0usize;
    let mut bytes = 0u64;
    while let Some(directory) = pending.pop() {
        let mut reader = tokio::fs::read_dir(directory).await?;
        while let Some(entry) = reader.next_entry().await? {
            entries += 1;
            if entries > 8192 {
                return Err(Error::EntryLimit);
            }
            let metadata = match tokio::fs::symlink_metadata(entry.path()).await {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(Error::ScratchIo(error)),
            };
            grapt_extensions::claude_plugin::snapshot::unlinked(&metadata)?;
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                bytes = bytes.saturating_add(metadata.len());
                if bytes > 192 * 1024 * 1024 {
                    return Err(Error::SizeLimit);
                }
            } else {
                return Err(Error::SpecialFile);
            }
        }
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("plugin Git containment could not be created")]
    Containment(#[source] processkit::Error),
    #[error("plugin Git could not start; install Git and check its executable permissions")]
    Spawn(#[source] processkit::Error),
    #[error("plugin Git wait failed")]
    Wait(#[source] std::io::Error),
    #[error("plugin Git descendant cleanup failed")]
    Descendants(#[source] processkit::Error),
    #[error("plugin Git output read failed")]
    Read(#[source] std::io::Error),
    #[error("plugin Git operation exceeded 120 seconds")]
    Deadline(#[source] tokio::time::error::Elapsed),
    #[error("plugin Git cleanup could not confirm process exit")]
    UnconfirmedKill(#[source] processkit::Error),
    #[error("plugin Git cleanup could not confirm process exit")]
    UnconfirmedWait(#[source] std::io::Error),
    #[error("plugin Git cleanup could not confirm process exit")]
    UnconfirmedDeadline(#[source] tokio::time::error::Elapsed),
    #[error("plugin filesystem operation refused: {:?}", .0.kind())]
    ScratchIo(#[from] std::io::Error),
    #[error("{0}")]
    ScratchLink(#[from] grapt_extensions::claude_plugin::snapshot::SnapshotError),
    #[error("plugin Git stdout is absent")]
    MissingStdout,
    #[error("plugin Git stderr is absent")]
    MissingStderr,
    #[error("plugin Git operation failed; check the remote source and revision")]
    Unsuccessful,
    #[error("plugin Git scratch monitor ended")]
    MonitorEnded,
    #[error("plugin Git output exceeded its bound")]
    OutputBound,
    #[error("plugin Git scratch exceeds 8192 entries")]
    EntryLimit,
    #[error("plugin Git scratch exceeds 192 MiB")]
    SizeLimit,
    #[error("plugin Git scratch contains a special file")]
    SpecialFile,
}

impl Error {
    fn unreaped(&self) -> bool {
        match self {
            Self::UnconfirmedKill(_) | Self::UnconfirmedWait(_) | Self::UnconfirmedDeadline(_) => {
                true
            }
            Self::Containment(_)
            | Self::Spawn(_)
            | Self::Wait(_)
            | Self::Descendants(_)
            | Self::Read(_)
            | Self::Deadline(_)
            | Self::ScratchIo(_)
            | Self::ScratchLink(_)
            | Self::MissingStdout
            | Self::MissingStderr
            | Self::Unsuccessful
            | Self::MonitorEnded
            | Self::OutputBound
            | Self::EntryLimit
            | Self::SizeLimit
            | Self::SpecialFile => false,
        }
    }
}
