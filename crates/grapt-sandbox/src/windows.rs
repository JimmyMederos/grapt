//! A private, single-use policy/receipt channel to the existing executable.
//! The helper inherits the terminal's streams and cleanup job. MXC receives
//! only the prepared environment and its own stdio handle allowlist.
use crate::plan::Plan;
use crate::receipt::{degraded, value, StartFailure, MAX_ACK};
use crate::{ContainedShellSpawner, Mxc, ShellRequest};
use grapt_types::RealizedEnforcement;
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

const FLAG: &str = "__grapt-mxc-shell";
const HANDLE_FLAG: &str = "__grapt-mxc-handle";
const MAX_REQUEST: usize = 1024 * 1024;
const START_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum WindowsSandboxError {
    #[error("sandbox helper image has no parent")]
    HelperImageHasNoParent,
    #[error("sandbox environment name is not Unicode")]
    EnvironmentNameNotUnicode,
    #[error("sandbox environment value is not Unicode")]
    EnvironmentValueNotUnicode,
    #[error("sandbox timeout exceeds native bound")]
    TimeoutExceedsNativeBound(#[source] std::num::TryFromIntError),
    #[error("sandbox request could not be encoded")]
    RequestNotEncodable(#[source] serde_json::Error),
    #[error("sandbox request exceeds 1 MiB")]
    RequestExceedsBound,
    #[error("sandbox IPC entropy unavailable")]
    EntropyUnavailable,
    #[error("sandbox IPC needs the runtime")]
    RuntimeAbsent(#[source] tokio::runtime::TryCurrentError),
    #[error("sandbox IPC unavailable")]
    PipeCreateFailed(#[source] std::io::Error),
    #[error("sandbox IPC handle unavailable")]
    HandleNotForwardable(#[source] std::io::Error),
    #[error("sandbox helper could not reach its owner")]
    OwnerUnreachable(#[source] std::io::Error),
    #[error("sandbox IPC handle is malformed")]
    InheritedHandleMalformed,
    #[error("sandbox IPC handle is unavailable")]
    InheritedHandleUnavailable(#[source] filedescriptor::Error),
}

#[derive(Debug, thiserror::Error)]
enum ExchangeError {
    #[error("sandbox helper did not connect")]
    HelperDidNotConnect(#[source] std::io::Error),
    #[error("sandbox IPC peer unavailable")]
    PeerUnavailable(#[source] filedescriptor::Error),
    #[error("sandbox IPC peer is not a pipe")]
    PeerIsNotAPipe,
    #[error("sandbox IPC peer identity unavailable")]
    PeerIdentityUnavailable(#[source] std::io::Error),
    #[error("sandbox IPC peer is not the launched helper")]
    PeerIsNotTheLaunchedHelper,
    #[error("sandbox policy handoff failed")]
    PolicyHandoffFailed(#[source] std::io::Error),
    #[error("sandbox helper exited without a receipt")]
    HelperExitedWithoutReceipt(#[source] std::io::Error),
    #[error("sandbox helper receipt exceeds bound")]
    ReceiptExceedsBound,
    #[error("sandbox helper receipt is incomplete")]
    ReceiptIncomplete(#[source] std::io::Error),
    #[error("sandbox helper receipt is malformed")]
    ReceiptMalformed(#[source] serde_json::Error),
    #[error("sandbox helper startup timed out after {} seconds", START_BOUND.as_secs())]
    Timeout(#[source] tokio::time::error::Elapsed),
    #[error("sandbox helper receipt names no native enforcement")]
    NoNativeEnforcement,
}

#[derive(Debug, thiserror::Error)]
enum HelperError {
    #[error("{0}")]
    Sandbox(#[from] WindowsSandboxError),
    #[error("{0}")]
    Scratch(#[from] crate::scratch::ScratchError),
    #[error("{0}")]
    Compound(#[source] crate::scratch::Compound),
    #[error("sandbox helper arguments are malformed")]
    ArgumentsMalformed,
    #[error("sandbox policy is absent")]
    PolicyAbsent(#[source] std::io::Error),
    #[error("sandbox policy exceeds bound")]
    PolicyExceedsBound,
    #[error("sandbox policy is incomplete")]
    PolicyIncomplete(#[source] std::io::Error),
    #[error("sandbox policy is malformed")]
    PolicyMalformed(#[source] serde_json::Error),
    #[error("{0}")]
    InterruptsUnavailable(#[source] InterruptsError),
    #[error("Sandbox write target count exceeds bound")]
    WriteTargetCountExceedsBound,
    #[error("sandbox process observation failed: {0}")]
    ObservationFailed(#[source] std::io::Error),
    #[error("sandbox kill failed: {0}")]
    KillFailed(#[source] std::io::Error),
    #[error("sandbox reap failed: {0}")]
    ReapFailed(#[source] std::io::Error),
    #[error("sandbox receipt was not delivered")]
    ReceiptNotDelivered(#[source] std::io::Error),
}

/// Bootstrap only the native broker. The authenticated policy message carries
/// the workspace and the command environment to the contained child.
pub fn broker_environment() -> impl Iterator<Item = (&'static str, OsString)> {
    ["SystemRoot", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (name, value)))
}

pub fn broker_directory(image: &std::path::Path) -> Result<PathBuf, WindowsSandboxError> {
    image
        .parent()
        .map(std::path::Path::to_path_buf)
        .ok_or(WindowsSandboxError::HelperImageHasNoParent)
}

#[derive(Serialize, Deserialize)]
struct Request {
    command_line: String,
    directory: PathBuf,
    environment: Vec<String>,
    timeout_ms: u32,
    plan: Plan,
    write_targets: Vec<PathBuf>,
}

/// Not Debug: the one-use name is an IPC capability, and the request can
/// contain environment secrets. The request never enters arguments or logs.
pub struct Pending {
    server: NamedPipeServer,
    request: Vec<u8>,
    name: OsString,
    _write_targets: Vec<crate::WriteTarget>,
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
        environment: impl IntoIterator<Item = (&'a OsStr, &'a OsStr)>,
        write_targets: &[crate::WriteTarget],
        timeout_ms: u64,
        draw_entropy: impl FnOnce() -> Option<grapt_types::Secret<[u8; 32]>>,
    ) -> Result<Self, WindowsSandboxError> {
        let request = Request {
            command_line,
            directory,
            environment: environment
                .into_iter()
                .map(|(name, value)| {
                    let name = name
                        .to_str()
                        .ok_or(WindowsSandboxError::EnvironmentNameNotUnicode)?;
                    let value = value
                        .to_str()
                        .ok_or(WindowsSandboxError::EnvironmentValueNotUnicode)?;
                    Ok(format!("{name}={value}"))
                })
                .collect::<Result<_, WindowsSandboxError>>()?,
            timeout_ms: timeout_ms
                .try_into()
                .map_err(WindowsSandboxError::TimeoutExceedsNativeBound)?,
            plan: plan.clone(),
            write_targets: write_targets
                .iter()
                .map(|target| target.path().to_path_buf())
                .collect(),
        };
        let request =
            serde_json::to_vec(&request).map_err(WindowsSandboxError::RequestNotEncodable)?;
        if request.len() > MAX_REQUEST {
            return Err(WindowsSandboxError::RequestExceedsBound);
        }
        let entropy = draw_entropy().ok_or(WindowsSandboxError::EntropyUnavailable)?;
        let suffix = entropy
            .expose()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let name = OsString::from(format!(r"\\.\pipe\grapt-mxc-{suffix}"));
        let runtime =
            tokio::runtime::Handle::try_current().map_err(WindowsSandboxError::RuntimeAbsent)?;
        let _entered = runtime.enter();
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .max_instances(1)
            .create(&name)
            .map_err(WindowsSandboxError::PipeCreateFailed)?;
        Ok(Self {
            server,
            request,
            name,
            _write_targets: write_targets.to_vec(),
        })
    }

    pub fn arguments(&self) -> [OsString; 2] {
        [OsString::from(FLAG), self.name.clone()]
    }

    pub async fn finish(mut self, expected_pid: u32) -> Result<RealizedEnforcement, StartFailure> {
        match tokio::time::timeout(START_BOUND, self.exchange(expected_pid)).await {
            Ok(result) => result,
            Err(elapsed) => Err(StartFailure::observed(ExchangeError::Timeout(elapsed))),
        }
    }

    async fn exchange(&mut self, expected_pid: u32) -> Result<RealizedEnforcement, StartFailure> {
        let exchange = async {
            self.server
                .connect()
                .await
                .map_err(ExchangeError::HelperDidNotConnect)?;
            let duplicate = filedescriptor::FileDescriptor::dup(&self.server)
                .and_then(|handle| handle.as_file())
                .map_err(ExchangeError::PeerUnavailable)?;
            use interprocess::os::windows::named_pipe::{pipe_mode::Bytes, PipeStream};
            let peer = PipeStream::<Bytes, Bytes>::try_from(
                std::os::windows::io::OwnedHandle::from(duplicate),
            )
            .map_err(|_| ExchangeError::PeerIsNotAPipe)?;
            // This duplicate only queries identity; it has no writes to linger.
            peer.assume_flushed();
            let pid = peer
                .client_process_id()
                .map_err(ExchangeError::PeerIdentityUnavailable)?;
            if pid != expected_pid {
                return Err(ExchangeError::PeerIsNotTheLaunchedHelper);
            }
            drop(peer);
            self.server
                .write_all(&(self.request.len() as u32).to_le_bytes())
                .await
                .map_err(ExchangeError::PolicyHandoffFailed)?;
            self.server
                .write_all(&self.request)
                .await
                .map_err(ExchangeError::PolicyHandoffFailed)?;
            let length =
                self.server
                    .read_u32_le()
                    .await
                    .map_err(ExchangeError::HelperExitedWithoutReceipt)? as usize;
            if length == 0 || length > MAX_ACK {
                return Err(ExchangeError::ReceiptExceedsBound);
            }
            let mut bytes = vec![0; length];
            self.server
                .read_exact(&mut bytes)
                .await
                .map_err(ExchangeError::ReceiptIncomplete)?;
            let value: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(ExchangeError::ReceiptMalformed)?;
            Ok(value)
        }
        .await
        .map_err(StartFailure::observed)?;
        match (
            exchange["enforcement"]["kind"].as_str(),
            exchange["enforcement"]["backend"].as_str(),
        ) {
            (Some("platform_sandbox"), Some("mxc")) if exchange["ran"] == true => {
                Ok(RealizedEnforcement::PlatformSandbox {
                    backend: "mxc".into(),
                })
            }
            (Some("degraded"), Some("mxc")) => Err(StartFailure::reported(exchange)),
            _ => Err(StartFailure::observed(ExchangeError::NoNativeEnforcement)),
        }
    }
}

/// The ConPTY root opens the policy channel itself and passes only its
/// private handle to the native helper. The owner authenticates the root PID,
/// so an earlier sandboxed process cannot preempt the channel and forge a receipt.
pub fn forwarded_command(
    program: &OsStr,
    args: &[OsString],
) -> Result<Option<windows_spawn::Command>, WindowsSandboxError> {
    let [flag, pipe] = args else { return Ok(None) };
    if flag != FLAG {
        return Ok(None);
    }
    let channel = open(pipe)?;
    let mut command = windows_spawn::Command::new(program);
    command
        .current_dir(broker_directory(std::path::Path::new(program))?)
        .env_clear()
        .envs(broker_environment())
        .arg(HANDLE_FLAG)
        .arg_handle(&channel)
        .map_err(WindowsSandboxError::HandleNotForwardable)?;
    Ok(Some(command))
}

pub fn helper_main(args: &[OsString]) -> Option<i32> {
    let flag = args.first()?;
    if flag != FLAG && flag != HANDLE_FLAG {
        return None;
    }
    let result = match args {
        [_, value] if flag == FLAG => open(value).map_err(HelperError::from).and_then(run),
        [_, value] => inherited(value).map_err(HelperError::from).and_then(run),
        _ => Err(HelperError::ArgumentsMalformed),
    };
    Some(result.unwrap_or_else(|reason| {
        eprintln!("{reason}");
        1
    }))
}

/// `SECURITY_IDENTIFICATION`: whoever serves the owner pipe may identify this
/// helper but never impersonate it.
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

fn open(pipe: &OsStr) -> Result<std::fs::File, WindowsSandboxError> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(pipe)
        .map_err(WindowsSandboxError::OwnerUnreachable)
}
fn inherited(value: &OsStr) -> Result<std::fs::File, WindowsSandboxError> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    struct Inherited(isize);
    impl AsRawHandle for Inherited {
        fn as_raw_handle(&self) -> RawHandle {
            self.0 as RawHandle
        }
    }
    let handle = value
        .to_str()
        .and_then(|s| s.parse::<isize>().ok())
        .filter(|v| *v > 0)
        .ok_or(WindowsSandboxError::InheritedHandleMalformed)?;
    // DuplicateHandle validates the numeric inherited handle before safe owned
    // adoption. No borrowed/raw handle is ever closed or adopted by our code.
    filedescriptor::FileDescriptor::dup(&Inherited(handle))
        .and_then(|handle| handle.as_file())
        .map_err(WindowsSandboxError::InheritedHandleUnavailable)
}
fn read_request(channel: &mut std::fs::File) -> Result<Request, HelperError> {
    let mut length = [0_u8; 4];
    channel
        .read_exact(&mut length)
        .map_err(HelperError::PolicyAbsent)?;
    let length = u32::from_le_bytes(length) as usize;
    if length == 0 || length > MAX_REQUEST {
        return Err(HelperError::PolicyExceedsBound);
    }
    let mut bytes = vec![0; length];
    channel
        .read_exact(&mut bytes)
        .map_err(HelperError::PolicyIncomplete)?;
    serde_json::from_slice(&bytes).map_err(HelperError::PolicyMalformed)
}

struct Prepared {
    interrupts: Interrupts,
    request: ShellRequest,
    targets: Vec<crate::WriteTarget>,
    scratch: Option<crate::scratch::PrivateScratch>,
}

fn prepare_launch(channel: &mut std::fs::File) -> Result<Prepared, HelperError> {
    let request = read_request(channel)?;
    let interrupts = hold_interrupts().map_err(HelperError::InterruptsUnavailable)?;
    if request.write_targets.len() > crate::MAX_POLICY_PATHS {
        return Err(HelperError::WriteTargetCountExceedsBound);
    }
    // The authenticated parent retains no-delete-sharing pins until this
    // handoff completes. Resolve while those names cannot be replaced, then
    // retain the helper's own native pins through the contained child lifetime.
    let mut policy = request.plan.policy();
    let mut environment = request.environment;
    let scratch = crate::scratch::PrivateScratch::attach(
        request.plan.private_temp_parent(),
        &mut policy,
        &mut environment,
    )?;
    let targets = match request
        .write_targets
        .iter()
        .map(|path| crate::WriteTarget::resolve(&policy, path))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(targets) => targets,
        Err(reason) => {
            let cleanup_err = crate::scratch::cleanup_after_stop(scratch, true);
            return Err(HelperError::Compound(crate::scratch::combine_errors(
                reason,
                [cleanup_err.map(crate::scratch::Cause::from)],
            )));
        }
    };
    let request = ShellRequest {
        command_line: request.command_line,
        working_directory: request.directory,
        environment,
        timeout_ms: request.timeout_ms,
        policy,
    };
    Ok(Prepared {
        interrupts,
        request,
        targets,
        scratch,
    })
}

fn run(mut channel: std::fs::File) -> Result<i32, HelperError> {
    let Prepared {
        interrupts: _interrupts,
        request,
        targets,
        scratch,
    } = prepare_launch(&mut channel).map_err(|reason| {
        let delivery = send(&mut channel, &degraded(reason.to_string()), Some(false));
        HelperError::Compound(crate::scratch::combine_errors(
            reason,
            [delivery.err().map(crate::scratch::Cause::from)],
        ))
    })?;
    let mut child = match Mxc.spawn_with_write_targets(&request, &targets) {
        Ok(child) => child,
        Err(failure) => {
            let cleanup_err =
                crate::scratch::cleanup_after_stop(scratch, !failure.effects_possible);
            let receipt_err = send(
                &mut channel,
                &failure.enforcement,
                (!failure.effects_possible).then_some(false),
            )
            .err();
            return Err(HelperError::Compound(crate::scratch::combine_errors(
                failure.reason,
                [
                    receipt_err.map(crate::scratch::Cause::from),
                    cleanup_err.map(crate::scratch::Cause::from),
                ],
            )));
        }
    };
    if let Err(reason) = send(&mut channel, &child.enforcement(), Some(true)) {
        let (kill_err, reap_err, stopped) = stop_and_reap_child(child);
        let cleanup_err = crate::scratch::cleanup_after_stop(scratch, stopped);
        return Err(stopped_failure(reason, kill_err, reap_err, cleanup_err));
    }
    drop(channel);
    let status = child.wait().map_err(HelperError::ObservationFailed);
    match status {
        Ok(code) => {
            // Drop the contained process handle so job/container teardown
            // completes before walking scratch.
            drop(child);
            let cleanup = scratch.map_or(Ok(()), crate::scratch::PrivateScratch::cleanup);
            let (exit_code, diagnostic) = crate::scratch::finish_with_exit_code(code, cleanup);
            if let Some(reason) = diagnostic {
                if code == 0 {
                    return Err(HelperError::Scratch(reason));
                }
                eprintln!("{reason}");
            }
            Ok(exit_code)
        }
        Err(wait_reason) => {
            let (kill_err, reap_err, stopped) = stop_and_reap_child(child);
            let cleanup_err = crate::scratch::cleanup_after_stop(scratch, stopped);
            Err(stopped_failure(
                wait_reason,
                kill_err,
                reap_err,
                cleanup_err,
            ))
        }
    }
}

/// A failure after launch, with what stopping the child and its scratch left behind.
fn stopped_failure(
    primary: HelperError,
    kill: Option<HelperError>,
    reap: Option<HelperError>,
    cleanup: Option<crate::scratch::ScratchError>,
) -> HelperError {
    use crate::scratch::Cause;
    HelperError::Compound(crate::scratch::combine_errors(
        primary,
        [
            kill.map(Cause::from),
            reap.map(Cause::from),
            cleanup.map(Cause::from),
        ],
    ))
}

fn stop_and_reap_child(
    mut child: crate::ContainedShell,
) -> (Option<HelperError>, Option<HelperError>, bool) {
    // Always terminate and wait() the full contained process tree, then drop
    // the handle: MXC try_wait() only observes foreground exit and leaves
    // descendant teardown to wait() / Drop.
    let kill_err = child.kill().err().map(HelperError::KillFailed);
    let reap_err = child.wait().err().map(HelperError::ReapFailed);
    let stopped = reap_err.is_none();
    drop(child);
    (kill_err, reap_err, stopped)
}

fn send(
    channel: &mut std::fs::File,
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
        .map_err(HelperError::ReceiptNotDelivered)
}

#[derive(Debug, thiserror::Error)]
pub enum QuoteError {
    #[error("sandbox argument is not Unicode")]
    ArgumentNotUnicode,
    #[error("sandbox argument contains NUL")]
    ArgumentContainsNul,
}

/// Microsoft CRT argument spelling for the native CreateProcess command line.
/// cmd's /S framing is supplied by the existing shell resolver separately.
pub fn quote(argument: &OsStr) -> Result<String, QuoteError> {
    let argument = argument.to_str().ok_or(QuoteError::ArgumentNotUnicode)?;
    if argument.contains('\0') {
        return Err(QuoteError::ArgumentContainsNul);
    }
    let mut out = String::from("\"");
    let mut slashes = 0;
    for character in argument.chars() {
        if character == '\\' {
            slashes += 1;
            continue;
        }
        if character == '"' {
            out.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
        } else {
            out.extend(std::iter::repeat_n('\\', slashes));
        }
        out.push(character);
        slashes = 0;
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    Ok(out)
}

/// Console interrupts reach every process on the console, the terminal shim
/// and this sandbox helper included. The default handler would end either
/// before it could confirm and report, so each takes Ctrl-C and Ctrl-Break itself: a live listener makes the
/// handler report them handled. The shell's own handling is unchanged; it
/// still receives each interrupt through the shared console.
pub struct Interrupts {
    _ctrl_c: tokio::signal::windows::CtrlC,
    _ctrl_break: tokio::signal::windows::CtrlBreak,
    _runtime: tokio::runtime::Runtime,
}

impl std::fmt::Debug for Interrupts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Interrupts").finish_non_exhaustive()
    }
}

pub fn hold_interrupts() -> Result<Interrupts, InterruptsError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(InterruptsError::Runtime)?;
    let entered = runtime.enter();
    let ctrl_c = tokio::signal::windows::ctrl_c().map_err(InterruptsError::InterruptHandler)?;
    let ctrl_break =
        tokio::signal::windows::ctrl_break().map_err(InterruptsError::InterruptHandler)?;
    drop(entered);
    Ok(Interrupts {
        _ctrl_c: ctrl_c,
        _ctrl_break: ctrl_break,
        _runtime: runtime,
    })
}

/// Why console interrupts could not be held.
#[derive(Debug, thiserror::Error)]
pub enum InterruptsError {
    #[error("terminal shim runtime unavailable: {0}")]
    Runtime(#[source] std::io::Error),
    #[error("terminal shim interrupt handler unavailable: {0}")]
    InterruptHandler(#[source] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_unrelated_pipe_client_receives_no_policy_or_environment() -> Result<(), String> {
        let root = std::fs::canonicalize(std::env::temp_dir()).map_err(|e| e.to_string())?;
        let plan = Plan {
            git_metadata_read_only: false,
            readable: vec![root.clone()],
            writable: vec![root.clone()],
            protected: vec![],
            denied: Vec::new(),
            network: false,
            private_temp_parent: None,
            file_placeholders: Vec::new(),
            protected_scratch_anchor: None,
            config_fences: Vec::new(),
        };
        let environment: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        let pending = Pending::prepare(
            &plan,
            "cmd.exe /D /C echo refused".into(),
            root,
            environment
                .iter()
                .map(|(k, v)| (k.as_os_str(), v.as_os_str())),
            &[],
            1000,
            || Some(grapt_types::Secret::new([0x5a; 32])),
        )
        .map_err(|e| e.to_string())?;
        let name = pending.name.clone();
        let client = tokio::task::spawn_blocking(move || {
            let file = open(&name).map_err(|e| e.to_string())?;
            let mut bytes = Vec::new();
            Read::take(file, 8)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            Ok::<_, String>(bytes)
        });
        let refusal = pending
            .finish(u32::MAX)
            .await
            .err()
            .ok_or("unrelated client was trusted")?;
        assert!(
            refusal.to_string().contains("not the launched helper"),
            "{refusal}"
        );
        assert!(
            client.await.map_err(|e| e.to_string())??.is_empty(),
            "policy reached an unrelated process"
        );
        Ok(())
    }
}
