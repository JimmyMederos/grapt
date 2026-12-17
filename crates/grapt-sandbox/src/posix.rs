//! Private policy handoff to the installed POSIX sandbox helper. Terminal
//! streams and process lifetime remain with the existing effect owner.
//! Apache-2.0); bounded private.
//! policy handoff replaces command-line policy and retains Grapt receipts.
use crate::plan::Plan;
use crate::receipt::{degraded, failure, receipt, value, StartFailure, MAX_ACK};
pub use crate::scratch::ScratchEntropyError;
use crate::scratch::{combine_errors, Cause, Compound, ScratchError};
use crate::{Bwrap, ContainedShellSpawner, ShellRequest};
use grapt_types::RealizedEnforcement;
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod grants;

const FLAG: &str = "__grapt-posix-shell";
const MAX_REQUEST: usize = 1024 * 1024;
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
pub enum PrepareError {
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
    Directory(#[source] crate::SandboxError),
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
    #[error("sandbox helper startup timed out after {} seconds", START_BOUND.as_secs())]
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

/// Why post-exit sandbox target cleanup failed to settle.
#[derive(Debug, thiserror::Error)]
pub enum SandboxSettleError {
    #[error("sandbox target cleanup task: {0}")]
    Join(#[source] tokio::task::JoinError),
    #[error("sandbox target cleanup did not finish within the settle bound")]
    Timeout(#[source] tokio::time::error::Elapsed),
    #[error("{0}")]
    Targets(#[source] crate::SandboxError),
}

/// Why a command line could not be quoted for the helper shell.
#[derive(Debug, thiserror::Error)]
pub enum CommandLineError {
    #[error("sandbox argument is not Unicode")]
    NotUnicode,
    #[error("sandbox argument contains NUL")]
    ContainsNul,
}

pub struct Pending {
    listener: tokio::net::UnixListener,
    request: Vec<u8>,
    path: PathBuf,
    identity: (u64, u64),
    plan: Plan,
    targets: Vec<crate::WriteTarget>,
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Pending").finish_non_exhaustive()
    }
}

impl Pending {
    pub fn prepare<'a>(
        plan: &Plan,
        command_line: String,
        directory: PathBuf,
        environment: impl IntoIterator<Item = (&'a std::ffi::OsStr, &'a std::ffi::OsStr)>,
        write_targets: &[crate::WriteTarget],
        timeout_ms: u64,
        draw_entropy: impl FnOnce() -> Option<grapt_types::Secret<[u8; 32]>>,
    ) -> Result<Self, PrepareError> {
        let request = Request {
            command_line,
            directory,
            timeout_ms: timeout_ms.try_into().map_err(PrepareError::TimeoutBound)?,
            plan: plan.clone(),
            write_targets: write_targets
                .iter()
                .map(|target| target.path().to_path_buf())
                .collect(),
            environment: environment
                .into_iter()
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
        let entropy = draw_entropy().ok_or(PrepareError::Entropy)?;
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
            targets: write_targets.to_vec(),
        };
        std::fs::set_permissions(&result.path, std::fs::Permissions::from_mode(0o600))
            .map_err(PrepareError::Permissions)?;
        Ok(result)
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    pub fn arguments(&self) -> [OsString; 2] {
        [FLAG.into(), self.path.as_os_str().into()]
    }

    pub async fn finish(mut self, expected_pid: u32) -> Result<RealizedEnforcement, StartFailure> {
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

pub fn helper_main(
    arguments: &[String],
    mut next_scratch_id: impl FnMut() -> Result<String, ScratchEntropyError>,
) -> Option<i32> {
    if arguments.first().is_none_or(|arg| arg != FLAG) {
        return None;
    }
    let result = match arguments {
        [_, path] => run(path, &mut next_scratch_id),
        _ => Err(HelperError::Arguments),
    };
    Some(result.unwrap_or_else(|reason| {
        eprintln!("{reason}");
        1
    }))
}

pub(crate) fn ensure_protected_scratch_anchor(anchor: Option<&Path>) -> Result<(), ScratchError> {
    // Only create/verify the exact scratch anchor planned by the host;
    // never scan policy.protected_paths by basename.
    if let Some(parent) = anchor.and_then(Path::parent) {
        crate::scratch::ensure_unix_scratch_anchor(parent)?;
    }
    Ok(())
}

fn read_request(channel: &mut std::os::unix::net::UnixStream) -> Result<Request, HelperError> {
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
    serde_json::from_slice(&bytes).map_err(HelperError::PolicyMalformed)
}

struct Prepared {
    interrupts: crate::LinuxInterrupts,
    backend: Bwrap,
    request: ShellRequest,
    targets: Vec<crate::WriteTarget>,
    scratch: Option<crate::scratch::PrivateScratch>,
}

/// No command can have started until this entire handoff succeeds.
fn prepare_launch(
    channel: &mut std::os::unix::net::UnixStream,
    next_scratch_id: &mut dyn FnMut() -> Result<String, ScratchEntropyError>,
) -> Result<Prepared, HelperError> {
    channel
        .set_read_timeout(Some(START_BOUND))
        .and_then(|()| channel.set_write_timeout(Some(START_BOUND)))
        .map_err(HelperError::Deadline)?;
    let interrupts = crate::LinuxInterrupts::new().map_err(HelperError::Interrupts)?;
    let request = read_request(channel)?;
    let mut policy = request.plan.policy();
    let mut environment = request.environment;
    // Consume the authenticated pins before scratch setup, so a refusal
    // cannot race the owner still sending its write targets.
    let targets = grants::receive(channel, &policy, &request.write_targets)?;
    let helper_exe = std::env::current_exe().map_err(HelperError::Image)?;
    let scratch = crate::scratch::PrivateScratch::attach(
        request.plan.private_temp_parent(),
        &request.plan.profile_scope_name(),
        next_scratch_id,
        &mut policy,
        &mut environment,
    )?;
    // When private_temp_parent is disabled because a write target overlaps the
    // host temp directory, ensure protected Unix 0700 scratch anchors exist at
    // launch time before Linux synthetic mount targets can create them with
    // default umask 0755.
    if scratch.is_none() {
        ensure_protected_scratch_anchor(request.plan.protected_scratch_anchor())?;
    }
    let request = ShellRequest {
        command_line: request.command_line,
        working_directory: request.directory,
        environment,
        timeout_ms: request.timeout_ms,
        policy,
    };
    Ok(Prepared {
        interrupts,
        backend: Bwrap::new(helper_exe),
        request,
        targets,
        scratch,
    })
}

fn run(
    path: &str,
    next_scratch_id: &mut dyn FnMut() -> Result<String, ScratchEntropyError>,
) -> Result<i32, HelperError> {
    let mut channel =
        std::os::unix::net::UnixStream::connect(path).map_err(HelperError::Connect)?;
    let Prepared {
        mut interrupts,
        backend,
        request,
        targets,
        scratch,
    } = prepare_launch(&mut channel, next_scratch_id).map_err(|reason| {
        let delivery = send(&mut channel, &degraded(reason.to_string()), Some(false));
        compound(reason, [delivery.err().map(Cause::from)])
    })?;
    let launch = ContainedShellSpawner::spawn_with_write_targets(&backend, &request, &targets);
    let mut child = match launch {
        Ok(child) => child,
        Err(error) => {
            let cleanup_err = crate::scratch::cleanup_after_stop(scratch, !error.effects_possible);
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
        let cleanup_err = crate::scratch::cleanup_after_stop(scratch, stopped);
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
            let cleanup = scratch.map_or(Ok(()), crate::scratch::PrivateScratch::cleanup);
            let (exit_code, diagnostic) = crate::scratch::finish_with_exit_code(code, cleanup);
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
            let cleanup_err = crate::scratch::cleanup_after_stop(scratch, stopped);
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
    mut child: crate::ContainedShell,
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

pub fn failed_cleanup(reason: &str, cleanup: &str) -> String {
    let Some(receipt) = receipt(reason) else {
        return failure(
            &degraded(reason),
            &format!("{reason}; cleanup: {cleanup}"),
            None,
        );
    };
    let receipt = StartFailure::reported(receipt).with_cleanup(cleanup);
    receipt.to_string()
}

pub async fn settle(plan: &Plan, bound: std::time::Duration) -> Result<(), SandboxSettleError> {
    let deadline = tokio::time::Instant::now() + bound;
    // Denied credential stores hold placeholders too, not just protected slots.
    let paths = std::sync::Arc::new(plan.settle_paths());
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

pub fn command_line(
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

    /// Where a stranding owner builds its sandbox; set only for that child.
    const STRAND_ROOT: &str = "GRAPT_TEST_STRAND_ROOT";

    /// A writable home whose absent `.netrc` is denied and held by a file.
    fn credential_plan(root: &Path) -> Plan {
        let netrc = root.join("home/.netrc");
        Plan {
            git_metadata_read_only: false,
            readable: vec!["/".into()],
            writable: vec![root.to_path_buf()],
            protected: Vec::new(),
            denied: vec![netrc.clone()],
            network: false,
            profile_scope: [0; 16],
            private_temp_parent: None,
            file_placeholders: vec![(netrc, Vec::new())],
            protected_scratch_anchor: None,
            config_fences: Vec::new(),
        }
    }

    /// The owner a killed helper stands for: it starts a contained command
    /// holding the `.netrc` placeholder, reports it running, and waits to be
    /// killed. Its destructors never run, so the placeholder is stranded.
    #[test]
    #[ignore = "runs only as the child of settle_sweeps_a_killed_owners_credential_placeholder"]
    fn stranding_owner() -> Result<(), Box<dyn std::error::Error>> {
        let Some(root) = std::env::var_os(STRAND_ROOT).map(PathBuf::from) else {
            return Ok(());
        };
        let request = ShellRequest {
            command_line: "sleep 60".into(),
            working_directory: root.clone(),
            environment: vec!["PATH=/usr/bin:/bin".into()],
            timeout_ms: 60_000,
            policy: credential_plan(&root).policy(),
        };
        let _running = Bwrap::new(root.join("helper")).spawn(&request)?;
        // Host procfs names the launcher by its host PID; a PID read inside
        // the sandbox would be namespace-local and must never be signalled.
        let mut launcher = None;
        for _ in 0..200 {
            let children = host_children("self")?;
            if let [pid] = children.as_slice() {
                if is_bwrap(*pid) {
                    launcher = Some(*pid);
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let launcher = launcher.ok_or("the owner's only child never became bwrap")?;
        std::fs::write(root.join("bwrap.pid"), launcher.to_string())?;
        std::fs::write(root.join("running"), "")?;
        std::thread::sleep(std::time::Duration::from_secs(60));
        Ok(())
    }

    /// Host PIDs of every thread's children of `pid` ("self" for this process).
    fn host_children(pid: &str) -> std::io::Result<Vec<i32>> {
        let mut children = Vec::new();
        for task in std::fs::read_dir(format!("/proc/{pid}/task"))? {
            let listed = std::fs::read_to_string(task?.path().join("children"))?;
            for child in listed.split_whitespace() {
                children.push(child.parse().map_err(std::io::Error::other)?);
            }
        }
        Ok(children)
    }

    fn is_bwrap(pid: i32) -> bool {
        std::fs::read(format!("/proc/{pid}/cmdline"))
            .is_ok_and(|line| line.starts_with(b"/usr/bin/bwrap\0"))
    }

    /// One host process, named by PID and start time so a reused PID never
    /// stands in for it.
    #[derive(Debug)]
    struct HostProcess {
        pid: i32,
        parent: i32,
        group: i32,
        started: u64,
    }

    impl HostProcess {
        fn read(pid: i32) -> Result<Self, Box<dyn std::error::Error>> {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
            // Fields after the parenthesised command: state, ppid, pgrp, ...
            let (_, fields) = stat.rsplit_once(") ").ok_or("malformed stat")?;
            let fields = fields.split_whitespace().collect::<Vec<_>>();
            let field = |index: usize| fields.get(index).ok_or("short stat");
            Ok(Self {
                pid,
                parent: field(1)?.parse()?,
                group: field(2)?.parse()?,
                started: field(19)?.parse()?,
            })
        }

        fn alive(&self) -> bool {
            Self::read(self.pid).is_ok_and(|now| now.started == self.started)
        }
    }

    /// Kill the owner's host bwrap groups after proving the recorded PID is
    /// that launcher; returns the sandbox's host process tree.
    fn stop_sandbox(
        root: &Path,
        owner: u32,
    ) -> Result<Vec<HostProcess>, Box<dyn std::error::Error>> {
        let raw_pid: i32 = std::fs::read_to_string(root.join("bwrap.pid"))?
            .trim()
            .parse()?;
        // Refusals are errors, not panics: the caller still kills and reaps
        // the owner before reporting them, and nothing unverified is signalled.
        let self_pid = i32::try_from(std::process::id())?;
        let owner = i32::try_from(owner)?;
        if raw_pid <= 1 || raw_pid == self_pid || raw_pid == owner {
            return Err(format!("refusing to signal process group {raw_pid}").into());
        }
        let launcher = HostProcess::read(raw_pid)?;
        if launcher.parent != owner || launcher.group != raw_pid || !is_bwrap(raw_pid) {
            return Err(format!("bwrap.pid {raw_pid} is not the owner's bwrap leader").into());
        }
        let mut tree = vec![launcher];
        let mut next = 0;
        while let Some(process) = tree.get(next) {
            for child in host_children(&process.pid.to_string())? {
                tree.push(HostProcess::read(child)?);
            }
            next += 1;
        }
        // bwrap's --new-session child leads a group of its own, so each group
        // led by a tree member is killed, deepest first and the launcher last.
        // A live leader still holds its PID; the owner holds the launcher's.
        for leader in tree
            .iter()
            .rev()
            .filter(|process| process.group == process.pid)
        {
            if leader.pid <= 1 || leader.pid == self_pid || leader.pid == owner {
                return Err(format!("refusing to signal process group {}", leader.pid).into());
            }
            if leader.alive() {
                nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(leader.pid),
                    nix::sys::signal::Signal::SIGKILL,
                )?;
            }
        }
        Ok(tree)
    }

    /// A helper killed while its command ran leaves its denied credential
    /// placeholder on the host; settling the plan removes it.
    #[tokio::test]
    async fn settle_sweeps_a_killed_owners_credential_placeholder(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Outside /tmp, which the contained command sees as a private mount.
        let image = std::env::current_exe()?;
        let tree = tempfile::Builder::new()
            .prefix("grapt-strand-")
            .tempdir_in(image.parent().ok_or("test image has no directory")?)?;
        let root = std::fs::canonicalize(tree.path())?;
        std::fs::create_dir(root.join("home"))?;
        let helper = root.join("helper");
        std::fs::write(
            &helper,
            "#!/bin/sh\nprintf 'GRAPT_BWRAP_READY\\n' >&2\nexec /bin/sh -c \"$3\"\n",
        )?;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700))?;
        let mut owner = std::process::Command::new(&image)
            .args(["--exact", "posix::tests::stranding_owner", "--ignored"])
            .env(STRAND_ROOT, &root)
            .stdout(std::process::Stdio::null())
            .spawn()?;
        let netrc = root.join("home/.netrc");
        let mut waited = 0;
        while !root.join("running").exists() && waited < 200 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            waited += 1;
        }
        let running = root.join("running").exists() && netrc.is_file();
        // The live owner keeps a killed launcher unreaped, so its PID and
        // group cannot be reused before the owner itself is killed.
        let sandbox = running.then(|| stop_sandbox(&root, owner.id())).transpose();
        owner.kill()?;
        owner.wait()?;
        assert!(running, "the contained command never held its placeholder");
        let sandbox = sandbox?.ok_or("the contained command never ran")?;
        let mut polls = 0;
        while sandbox.iter().any(|process| process.alive()) && polls < 500 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            polls += 1;
        }
        assert!(
            !sandbox.iter().any(|process| process.alive()),
            "the killed owner's sandbox outlived the test"
        );
        assert!(
            netrc.is_file(),
            "the killed owner's placeholder was not stranded"
        );
        settle(&credential_plan(&root), std::time::Duration::from_secs(10)).await?;
        assert!(
            !netrc.exists(),
            "settling left the denied credential placeholder on the host"
        );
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
            file_placeholders: Vec::new(),
            protected_scratch_anchor: None,
            config_fences: Vec::new(),
        };
        let environment: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        let pending = Pending::prepare(
            &plan,
            "printf SHOULD_NOT_RUN".into(),
            root,
            environment
                .iter()
                .map(|(k, v)| (k.as_os_str(), v.as_os_str())),
            &[],
            1000,
            || Some(grapt_types::Secret::new([0x5a; 32])),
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
