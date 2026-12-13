//! Private policy handoff to the installed POSIX sandbox helper. Terminal
//! streams and process lifetime remain with the existing effect owner.
//! Apache-2.0); bounded private.
//! policy handoff replaces command-line policy and retains Grapt receipts.
use super::scratch::{combine_errors, Cause, Compound, ScratchError};
use super::*;
use crate::process_control::SandboxSettleError;
use grapt_sandbox::{Bwrap, ContainedShellSpawner, ShellRequest};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod grants;

const FLAG: &str = "__grapt-posix-shell";
const MAX_REQUEST: usize = 1024 * 1024;
const MAX_ACK: usize = 4096;
const START_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Serialize, Deserialize)]
struct Request {
    command_line: String,
    directory: PathBuf,
    environment: Vec<String>,
    timeout_ms: u32,
    plan: Plan,
    write_targets: Vec<PathBuf>,
}

/// Why the private policy handoff could not be prepared.
#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum PrepareError {
    #[error("sandbox timeout exceeds native bound")]
    TimeoutBound(#[source] std::num::TryFromIntError),
    #[error("sandbox environment name is not Unicode")]
    EnvironmentName,
    #[error("sandbox environment value is not Unicode")]
    EnvironmentValue,
    #[error("sandbox request could not be encoded")]
    Encode(#[source] serde_json::Error),
    #[error("sandbox request exceeds 1 MiB")]
    RequestBound,
    #[error("sandbox IPC entropy unavailable")]
    Entropy,
    #[error("{0}")]
    Directory(#[source] grapt_sandbox::SandboxError),
    #[error("sandbox IPC needs the runtime")]
    Runtime(#[source] tokio::runtime::TryCurrentError),
    #[error("sandbox IPC unavailable")]
    Bind(#[source] std::io::Error),
    #[error("sandbox IPC identity unavailable")]
    Identity(#[source] std::io::Error),
    #[error("sandbox IPC permissions unavailable")]
    Permissions(#[source] std::io::Error),
}

/// Why the helper's start could not be confirmed over its channel.
#[derive(Debug, thiserror::Error)]
enum ExchangeError {
    #[error("sandbox helper did not connect")]
    Accept(#[source] std::io::Error),
    #[error("sandbox IPC peer identity unavailable")]
    PeerIdentity(#[source] std::io::Error),
    #[error("sandbox IPC peer is not the launched helper")]
    ForeignPeer,
    #[error("sandbox policy handoff failed")]
    Handoff(#[source] std::io::Error),
    #[error("{0}")]
    Pins(#[from] grants::PinSendError),
    #[error("sandbox helper exited without a receipt")]
    NoReceipt(#[source] std::io::Error),
    #[error("sandbox helper receipt exceeds bound")]
    ReceiptBound,
    #[error("sandbox helper receipt is incomplete")]
    ReceiptIncomplete(#[source] std::io::Error),
    #[error("sandbox helper receipt is malformed")]
    ReceiptMalformed(#[source] serde_json::Error),
    #[error("sandbox helper startup timed out")]
    Timeout(#[source] tokio::time::error::Elapsed),
    #[error("sandbox helper receipt names no native enforcement")]
    NoNativeEnforcement,
}

/// Why the installed helper did not run the command it was handed.
#[derive(Debug, thiserror::Error)]
enum HelperError {
    #[error("sandbox helper arguments are malformed")]
    Arguments,
    #[error("{0}")]
    Interrupts(#[source] std::io::Error),
    #[error("sandbox helper could not reach its owner")]
    Connect(#[source] std::io::Error),
    #[error("sandbox IPC deadline unavailable")]
    Deadline(#[source] std::io::Error),
    #[error("sandbox policy is absent")]
    PolicyAbsent(#[source] std::io::Error),
    #[error("sandbox policy exceeds bound")]
    PolicyBound,
    #[error("sandbox policy is incomplete")]
    PolicyIncomplete(#[source] std::io::Error),
    #[error("sandbox policy is malformed")]
    PolicyMalformed(#[source] serde_json::Error),
    #[error("sandbox helper image unavailable")]
    Image(#[source] std::io::Error),
    #[error("{0}")]
    Scratch(#[from] ScratchError),
    #[error("{0}")]
    Pins(#[from] grants::PinReceiveError),
    #[error("sandbox receipt was not delivered")]
    Receipt(#[source] std::io::Error),
    #[error("sandbox process observation failed: {0}")]
    Observation(#[source] std::io::Error),
    #[error("sandbox kill failed: {0}")]
    Kill(#[source] std::io::Error),
    #[error("sandbox reap failed: {0}")]
    Reap(#[source] std::io::Error),
    #[error("{0}")]
    Compound(#[source] Compound),
}

/// Why a command line could not be quoted for the helper shell.
#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum CommandLineError {
    #[error("sandbox argument is not Unicode")]
    NotUnicode,
    #[error("sandbox argument contains NUL")]
    ContainsNul,
}

pub(in crate::tools) struct Pending {
    listener: tokio::net::UnixListener,
    request: Vec<u8>,
    path: PathBuf,
    identity: (u64, u64),
    plan: Plan,
    targets: Vec<grapt_sandbox::WriteTarget>,
}

impl Pending {
    pub(in crate::tools) fn prepare(
        plan: &Plan,
        command_line: String,
        directory: PathBuf,
        environment: &crate::tools::shell_environment::Environment,
        timeout_ms: u64,
    ) -> Result<Self, PrepareError> {
        let request = Request {
            command_line,
            directory,
            timeout_ms: timeout_ms.try_into().map_err(PrepareError::TimeoutBound)?,
            plan: plan.clone(),
            write_targets: environment
                .write_targets()
                .iter()
                .map(|target| target.path().to_path_buf())
                .collect(),
            environment: environment
                .iter()
                .map(|(name, value)| {
                    Ok(format!(
                        "{}={}",
                        name.to_str().ok_or(PrepareError::EnvironmentName)?,
                        value.to_str().ok_or(PrepareError::EnvironmentValue)?
                    ))
                })
                .collect::<Result<_, PrepareError>>()?,
        };
        let request = serde_json::to_vec(&request).map_err(PrepareError::Encode)?;
        if request.len() > MAX_REQUEST {
            return Err(PrepareError::RequestBound);
        }
        let entropy = grapt_store::OsEntropy::draw_256().map_err(|_| PrepareError::Entropy)?;
        let suffix = entropy
            .expose()
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        // The protected registry keeps this path within sockaddr_un's limit
        // and prevents another contained command from replacing the listener.
        // No policy or environment content enters its name or process arguments.
        let path = Bwrap::ipc_directory(&plan.profile_scope_name())
            .map_err(PrepareError::Directory)?
            .join(suffix);
        let runtime = tokio::runtime::Handle::try_current().map_err(PrepareError::Runtime)?;
        let _entered = runtime.enter();
        let listener = tokio::net::UnixListener::bind(&path).map_err(PrepareError::Bind)?;
        let metadata = std::fs::symlink_metadata(&path).map_err(PrepareError::Identity)?;
        let result = Self {
            listener,
            request,
            path,
            identity: (metadata.dev(), metadata.ino()),
            plan: plan.clone(),
            targets: environment.write_targets().to_vec(),
        };
        std::fs::set_permissions(&result.path, std::fs::Permissions::from_mode(0o600))
            .map_err(PrepareError::Permissions)?;
        Ok(result)
    }

    pub(in crate::tools) fn plan(&self) -> &Plan {
        &self.plan
    }

    pub(in crate::tools) fn arguments(&self) -> [OsString; 2] {
        [FLAG.into(), self.path.as_os_str().into()]
    }

    pub(in crate::tools) async fn finish(
        mut self,
        expected_pid: u32,
    ) -> Result<RealizedEnforcement, StartFailure> {
        match tokio::time::timeout(START_BOUND, self.exchange(expected_pid)).await {
            Ok(result) => result,
            Err(elapsed) => Err(StartFailure::observed(ExchangeError::Timeout(elapsed))),
        }
    }

    async fn exchange(&mut self, expected_pid: u32) -> Result<RealizedEnforcement, StartFailure> {
        let exchange = async {
            let (mut channel, _) = self
                .listener
                .accept()
                .await
                .map_err(ExchangeError::Accept)?;
            let peer = channel.peer_cred().map_err(ExchangeError::PeerIdentity)?;
            if peer.pid().and_then(|pid| u32::try_from(pid).ok()) != Some(expected_pid) {
                return Err(ExchangeError::ForeignPeer);
            }
            channel
                .write_all(&(self.request.len() as u32).to_le_bytes())
                .await
                .map_err(ExchangeError::Handoff)?;
            channel
                .write_all(&self.request)
                .await
                .map_err(ExchangeError::Handoff)?;
            grants::send(&channel, &self.targets).await?;
            let length = channel
                .read_u32_le()
                .await
                .map_err(ExchangeError::NoReceipt)? as usize;
            if length == 0 || length > MAX_ACK {
                return Err(ExchangeError::ReceiptBound);
            }
            let mut bytes = vec![0; length];
            channel
                .read_exact(&mut bytes)
                .await
                .map_err(ExchangeError::ReceiptIncomplete)?;
            serde_json::from_slice::<serde_json::Value>(&bytes)
                .map_err(ExchangeError::ReceiptMalformed)
        }
        .await
        .map_err(StartFailure::observed)?;
        match (
            exchange["enforcement"]["kind"].as_str(),
            exchange["enforcement"]["backend"].as_str(),
        ) {
            (Some("platform_sandbox"), Some("bwrap")) if exchange["ran"] == true => {
                Ok(RealizedEnforcement::PlatformSandbox {
                    backend: "bwrap".into(),
                })
            }
            (Some("degraded"), Some("bwrap")) => Err(StartFailure::reported(exchange)),
            _ => Err(StartFailure::observed(ExchangeError::NoNativeEnforcement)),
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Ok(metadata) = std::fs::symlink_metadata(&self.path) {
            if metadata.file_type().is_socket() && (metadata.dev(), metadata.ino()) == self.identity
            {
                let _remove = std::fs::remove_file(&self.path);
            }
        }
    }
}

pub(crate) fn helper_main(arguments: &[String]) -> Option<i32> {
    if arguments.first().is_none_or(|arg| arg != FLAG) {
        return None;
    }
    let result = match arguments {
        [_, path] => run(path),
        _ => Err(HelperError::Arguments),
    };
    Some(result.unwrap_or_else(|reason| {
        eprintln!("{reason}");
        1
    }))
}

pub(super) fn ensure_protected_scratch_anchor(anchor: Option<&Path>) -> Result<(), ScratchError> {
    // Only create/verify the exact scratch anchor planned by the host;
    // never scan policy.protected_paths by basename.
    if let Some(parent) = anchor.and_then(Path::parent) {
        super::scratch::ensure_unix_scratch_anchor(parent)?;
    }
    Ok(())
}

fn run(path: &str) -> Result<i32, HelperError> {
    let mut interrupts = grapt_sandbox::LinuxInterrupts::new().map_err(HelperError::Interrupts)?;
    let mut channel =
        std::os::unix::net::UnixStream::connect(path).map_err(HelperError::Connect)?;
    channel
        .set_read_timeout(Some(START_BOUND))
        .and_then(|()| channel.set_write_timeout(Some(START_BOUND)))
        .map_err(HelperError::Deadline)?;
    let mut length = [0; 4];
    channel
        .read_exact(&mut length)
        .map_err(HelperError::PolicyAbsent)?;
    let length = u32::from_le_bytes(length) as usize;
    if length == 0 || length > MAX_REQUEST {
        return Err(HelperError::PolicyBound);
    }
    let mut bytes = vec![0; length];
    channel
        .read_exact(&mut bytes)
        .map_err(HelperError::PolicyIncomplete)?;
    let request: Request = serde_json::from_slice(&bytes).map_err(HelperError::PolicyMalformed)?;
    let mut policy = request.plan.policy();
    let mut environment = request.environment;
    let helper_exe = std::env::current_exe().map_err(HelperError::Image)?;
    let scratch =
        super::scratch::PrivateScratch::attach(&request.plan, &mut policy, &mut environment)?;
    // When private_temp_parent is disabled because a write target overlaps the
    // host temp directory, ensure protected Unix 0700 scratch anchors exist at
    // launch time before Linux synthetic mount targets can create them with
    // default umask 0755.
    if scratch.is_none() {
        ensure_protected_scratch_anchor(request.plan.protected_scratch_anchor())?;
    }
    let targets = match grants::receive(&channel, &policy, &request.write_targets) {
        Ok(targets) => targets,
        Err(reason) => {
            let cleanup_err = super::scratch::cleanup_after_stop(scratch, true);
            return Err(compound(
                HelperError::Pins(reason),
                [cleanup_err.map(Cause::from)],
            ));
        }
    };
    let request = ShellRequest {
        command_line: request.command_line,
        working_directory: request.directory,
        environment,
        timeout_ms: request.timeout_ms,
        policy,
    };
    let backend = Bwrap::new(helper_exe);
    let launch = ContainedShellSpawner::spawn_with_write_targets(&backend, &request, &targets);
    let mut child = match launch {
        Ok(child) => child,
        Err(error) => {
            let cleanup_err = super::scratch::cleanup_after_stop(scratch, !error.effects_possible);
            let receipt_err = send(
                &mut channel,
                &error.enforcement,
                (!error.effects_possible).then_some(false),
            )
            .err();
            return Err(compound(
                error,
                [receipt_err.map(Cause::from), cleanup_err.map(Cause::from)],
            ));
        }
    };
    if let Err(reason) = send(&mut channel, &child.enforcement(), Some(true)) {
        let (kill_err, reap_err, stopped) = stop_and_reap_child(child);
        let cleanup_err = super::scratch::cleanup_after_stop(scratch, stopped);
        return Err(compound(
            reason,
            after_stop(kill_err, reap_err, cleanup_err),
        ));
    }
    drop(channel);
    let status = interrupts
        .wait(&mut child)
        .map_err(HelperError::Observation);
    match status {
        Ok(code) => {
            drop(child);
            let cleanup = scratch.map_or(Ok(()), super::scratch::PrivateScratch::cleanup);
            let (exit_code, diagnostic) = super::scratch::finish_with_exit_code(code, cleanup);
            if let Some(reason) = diagnostic {
                if code == 0 {
                    return Err(reason.into());
                }
                eprintln!("{reason}");
            }
            Ok(exit_code)
        }
        Err(wait_reason) => {
            let (kill_err, reap_err, stopped) = stop_and_reap_child(child);
            let cleanup_err = super::scratch::cleanup_after_stop(scratch, stopped);
            Err(compound(
                wait_reason,
                after_stop(kill_err, reap_err, cleanup_err),
            ))
        }
    }
}

/// A helper failure with the secondary failures it left behind.
fn compound<const N: usize>(primary: impl Into<Cause>, extras: [Option<Cause>; N]) -> HelperError {
    HelperError::Compound(combine_errors(primary, extras))
}

/// The secondary failures of stopping a child and releasing its scratch.
fn after_stop(
    kill: Option<HelperError>,
    reap: Option<HelperError>,
    cleanup: Option<ScratchError>,
) -> [Option<Cause>; 3] {
    [
        kill.map(Cause::from),
        reap.map(Cause::from),
        cleanup.map(Cause::from),
    ]
}

fn stop_and_reap_child(
    mut child: grapt_sandbox::ContainedShell,
) -> (Option<HelperError>, Option<HelperError>, bool) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        drop(child);
        return (None, None, true);
    }
    let kill_err = child.kill().err().map(HelperError::Kill);
    let reap_err = child.wait().err().map(HelperError::Reap);
    let stopped = reap_err.is_none();
    drop(child);
    (kill_err, reap_err, stopped)
}

fn send(
    channel: &mut std::os::unix::net::UnixStream,
    enforcement: &RealizedEnforcement,
    ran: Option<bool>,
) -> Result<(), HelperError> {
    let bytes = serde_json::json!({"enforcement":value(enforcement),"ran":ran})
        .to_string()
        .into_bytes();
    channel
        .write_all(&(bytes.len() as u32).to_le_bytes())
        .and_then(|()| channel.write_all(&bytes))
        .and_then(|()| channel.flush())
        .map_err(HelperError::Receipt)
}

pub(in crate::tools) fn failed_cleanup(reason: &str, cleanup: &str) -> String {
    let Some(mut receipt) = super::receipt(reason) else {
        return failure(
            &degraded(reason),
            &format!("{reason}; cleanup: {cleanup}"),
            None,
        );
    };
    let detail = receipt["error"]
        .as_str()
        .or_else(|| receipt["enforcement"]["reason"].as_str())
        .unwrap_or("sandbox startup failed");
    receipt["error"] = serde_json::json!(format!("{detail}; cleanup: {cleanup}"));
    receipt.to_string()
}

/// Every path a contained command may hold a placeholder under: protected
/// slots and denied credential stores alike.
fn placeholder_paths(plan: &Plan) -> Vec<PathBuf> {
    plan.protected.iter().chain(&plan.denied).cloned().collect()
}

pub(in crate::tools) async fn settle(plan: &Plan) -> Result<(), SandboxSettleError> {
    let deadline = tokio::time::Instant::now() + crate::tools::terminal::STOP_SETTLE_BOUND;
    let paths = std::sync::Arc::new(placeholder_paths(plan));
    loop {
        let protected = std::sync::Arc::clone(&paths);
        let mut task = tokio::task::spawn_blocking(move || {
            Bwrap::cleanup_targets(&protected).map_err(SandboxSettleError::Targets)
        });
        let result = match tokio::time::timeout_at(deadline, &mut task).await {
            Ok(joined) => joined.map_err(SandboxSettleError::Join)?,
            Err(error) => {
                task.abort();
                return Err(SandboxSettleError::Timeout(error));
            }
        };
        match result {
            Ok(()) => return Ok(()),
            Err(reason) => {
                let retry = tokio::time::Instant::now() + std::time::Duration::from_millis(10);
                if retry >= deadline {
                    return Err(reason);
                }
                tokio::time::sleep_until(retry).await;
            }
        }
    }
}

pub(in crate::tools) fn command_line(
    program: &std::ffi::OsStr,
    arguments: &[OsString],
) -> Result<String, CommandLineError> {
    std::iter::once(program)
        .chain(arguments.iter().map(OsString::as_os_str))
        .map(|arg| {
            let arg = arg.to_str().ok_or(CommandLineError::NotUnicode)?;
            if arg.contains('\0') {
                return Err(CommandLineError::ContainsNul);
            }
            Ok(format!("'{}'", arg.replace('\'', "'\\''")))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|parts| format!("exec {}", parts.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A killed helper strands denied credential-file placeholders as well
    /// as protected ones; settling must sweep every one of them.
    #[test]
    fn settle_sweeps_denied_credential_placeholders() -> Result<(), Box<dyn std::error::Error>> {
        use crate::catalog_config::{CatalogEnvironment, CatalogSources};
        let root = std::env::temp_dir().join(format!("grapt-settle-denied-{}", std::process::id()));
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace)?;
        std::fs::create_dir_all(root.join("home"))?;
        std::fs::create_dir_all(root.join("config"))?;
        let sources = CatalogSources::read(&workspace, CatalogEnvironment::isolated(&root))?;
        let plan = Plan::read(&workspace, &sources)?.ok_or("isolation should default on")?;
        let swept = placeholder_paths(&plan);
        assert!(!plan.credential_files.is_empty());
        for (file, _) in &plan.credential_files {
            assert!(swept.contains(file), "{} is never swept", file.display());
        }
        for path in plan.protected.iter().chain(&plan.denied) {
            assert!(swept.contains(path), "{} is never swept", path.display());
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
    #[tokio::test]
    async fn unrelated_unix_peer_receives_no_policy_or_environment() -> Result<(), String> {
        let root = std::fs::canonicalize(std::env::temp_dir()).map_err(|e| e.to_string())?;
        let plan = Plan {
            git_metadata_read_only: false,
            readable: vec![root.clone()],
            writable: vec![root.clone()],
            protected: vec![],
            denied: Vec::new(),
            network: false,
            #[cfg(unix)]
            profile_scope: [0; 16],
            private_temp_parent: None,
            git_pointers: Vec::new(),
            credential_files: Vec::new(),
            protected_scratch_anchor: None,
        };
        let environment = crate::tools::shell_environment::Environment::parent()?;
        let pending = Pending::prepare(
            &plan,
            "printf SHOULD_NOT_RUN".into(),
            root,
            &environment,
            1000,
        )
        .map_err(|e| e.to_string())?;
        let path = pending.path.clone();
        let peer = tokio::spawn(async move {
            let channel = tokio::net::UnixStream::connect(path)
                .await
                .map_err(|e| e.to_string())?;
            let mut bytes = Vec::new();
            channel
                .take(8)
                .read_to_end(&mut bytes)
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>(bytes)
        });
        let refusal = pending
            .finish(u32::MAX)
            .await
            .err()
            .ok_or("unrelated peer was trusted")?;
        assert!(
            refusal.to_string().contains("not the launched helper"),
            "{refusal}"
        );
        assert!(
            std::error::Error::source(&refusal)
                .and_then(|cause| cause.downcast_ref::<ExchangeError>())
                .is_some_and(|cause| matches!(cause, ExchangeError::ForeignPeer)),
            "the refusal lost its peer cause"
        );
        assert!(
            peer.await.map_err(|e| e.to_string())??.is_empty(),
            "policy reached an unrelated process"
        );
        Ok(())
    }
}
