//! Safe Windows terminal I/O behind the existing session registry.
//! Copyright 2025 OpenAI.
//! Apache-2.0; Modified by Grapt: safe native I/O and bounded registry ownership.
//! Both modes run inside a cleanup job whose job-wide exit is confirmed before
//! cleanup is reported complete: pipes directly, a pseudoconsole through the
//! terminal shim. Process cleanup is separate from the security sandbox.
use super::*;
use crate::tools::sandbox::windows::{broker_directory, broker_environment};
use crate::tools::terminal::{shim_protocol, windows_job, windows_shim};
use conpty_oxide::{blocking, ConPtyBackend, PtyController, SessionOptions, Size};
use grapt_tools::local::terminal::stop::{
    Root, Step, Stop, StopError, StopKind, CONFIRM_BOUND, REPORT_GRACE,
};
use shim_protocol::{Evidence, ShellLaunch};
use std::io::{Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf, Prefix};
use windows_job::ConfirmedJob;
use windows_spawn::{Command, CreationFlags, Stdio};

pub(in crate::tools::terminal) struct Spawned {
    pub control: Arc<Mutex<Control>>,
    pub readers: Vec<Box<dyn Read + Send>>,
    pub writer: Box<dyn Write + Send>,
    pub enforcement: RealizedEnforcement,
    armed: bool,
}
impl Drop for Spawned {
    fn drop(&mut self) {
        if self.armed {
            let _result = lock(&self.control).cancel();
        }
    }
}
impl Spawned {
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

enum Child {
    Terminal {
        child: blocking::Child,
        controller: Option<PtyController>,
        link: windows_shim::Link,
    },
    Pipes {
        child: windows_spawn::Child,
        job: ConfirmedJob,
    },
}
/// A root exit whose job-wide cleanup is still being confirmed.
struct Settling {
    code: u32,
    deadline: tokio::time::Instant,
    failure: Option<Arc<crate::process_control::ShellCleanupError>>,
}
pub(in crate::tools::terminal) struct Control {
    child: Child,
    signallable: bool,
    settling: Option<Settling>,
    stop: Stop<RootError>,
}
impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalControl")
            .field("signallable", &self.signallable)
            .finish_non_exhaustive()
    }
}
impl Control {
    /// PTY commands report the diagnostic from their owning console shim.
    pub fn finish_msys_observation(&self) -> Option<bool> {
        match &self.child {
            Child::Pipes { job, .. } => {
                job.stop_msys();
                Some(job.observed_msys())
            }
            Child::Terminal { .. } => None,
        }
    }

    /// Stop the root within the shared bounds (see `stop`): the shim stops
    /// and confirms the shell's job itself; if it cannot be asked or does not
    /// finish in time the pseudoconsole is killed and cleanup stays
    /// unconfirmed.
    pub fn cancel(&mut self) -> Result<(), ControlError> {
        if !self.signallable || self.settling.is_some() {
            return Ok(());
        }
        let now = tokio::time::Instant::now();
        self.stop.request(&mut self.child, StopKind::Terminate, now);
        Ok(())
    }
    /// A console Ctrl-C was written but the command is still running: an
    /// ancestor may have disabled console Ctrl-C, which every descendant
    /// inherits. End the job with the Ctrl-C exit status instead, within the
    /// same bounds as a stop. `Ok(false)` when the root had already exited.
    pub fn force_interrupt(&mut self) -> Result<bool, ControlError> {
        if !self.signallable || self.settling.is_some() {
            return Ok(false);
        }
        let now = tokio::time::Instant::now();
        Ok(self.stop.request(&mut self.child, StopKind::Interrupt, now))
    }
    pub fn interrupt(&mut self) -> Result<(), ControlError> {
        if !self.signallable {
            return Err(ControlError::AlreadyExited);
        }
        match &self.child {
            Child::Terminal { .. } => Err(ControlError::UseStdin),
            // A pipe child has no console control channel. Keep cancellation
            // available by terminating only its owned job, using Windows' native
            // control-C exit code. The tool description discloses this fallback.
            Child::Pipes { job, .. } => job
                .terminate_observed(0xC000_013A)
                .map_err(ControlError::Interrupt),
        }
    }
    /// The root's exit and cleanup outcome, once job-wide exit is confirmed
    /// or its bound has expired. Until then the exit is withheld, so the
    /// terminal's capacity stays reserved.
    pub fn poll(&mut self) -> Result<Option<ExitObservation>, ControlError> {
        if !self.signallable {
            return Ok(None);
        }
        let now = tokio::time::Instant::now();
        if self.settling.is_none() {
            let code = match self.stop.step(&mut self.child, now) {
                Step::Running => return Ok(None),
                Step::Exited(code) => code,
                // The supervisor settles this as a failure: cleanup stays
                // unconfirmed and the terminal keeps its capacity.
                Step::Failed(reason) => return Err(ControlError::Stop(reason)),
            };
            self.settling = Some(match &self.child {
                // The root's exit ends the command; its descendants stop now.
                Child::Pipes { job, .. } => Settling {
                    code,
                    deadline: now + CONFIRM_BOUND,
                    failure: job.terminate_observed(1).err().map(Arc::new),
                },
                Child::Terminal { .. } => Settling {
                    code,
                    deadline: now + REPORT_GRACE,
                    failure: None,
                },
            });
        }
        let Some(settling) = self.settling.as_ref() else {
            return Ok(None);
        };
        let expired = now >= settling.deadline;
        let evidence = match (&settling.failure, &self.child) {
            (Some(failure), _) => Evidence::Unconfirmed(ProcessCleanup::Job(Arc::clone(failure))),
            (None, Child::Pipes { job, .. }) => job
                .observe_cleanup(expired)
                .map_error(|error| ProcessCleanup::Job(Arc::new(error))),
            (None, Child::Terminal { link, .. }) => match link.heard() {
                windows_shim::Heard::Nothing => Evidence::Pending,
                windows_shim::Heard::Report(report) => {
                    shim_protocol::report_evidence(&report, settling.code)
                        .map_error(ProcessCleanup::CleanupReport)
                }
                windows_shim::Heard::Closed(reason) => {
                    Evidence::Unconfirmed(ProcessCleanup::Shim(reason))
                }
            },
        };
        let Some(cleanup) =
            shim_protocol::settle(evidence, expired, || ProcessCleanup::ReportMissing)
        else {
            return Ok(None);
        };
        let code = settling.code;
        self.signallable = false;
        if let Child::Terminal { controller, .. } = &mut self.child {
            controller.take();
        }
        // Windows uses all 32 bits for exit status. Preserve its bit pattern.
        Ok(Some((i32::from_ne_bytes(code.to_ne_bytes()), cleanup)))
    }
}

impl Root for Child {
    type Error = RootError;

    fn exit(&mut self) -> Result<Option<u32>, RootError> {
        Ok(match self {
            Child::Terminal { child, .. } => child
                .try_wait()
                .map_err(RootError::ObservePty)?
                .map(|status| u32::from_ne_bytes(status.code().to_ne_bytes())),
            Child::Pipes { child, .. } => match child.try_wait().map_err(RootError::Observe)? {
                Some(status) => Some(u32::from_ne_bytes(
                    status.code().ok_or(RootError::NoExitCode)?.to_ne_bytes(),
                )),
                None => None,
            },
        })
    }
    fn request(&mut self, kind: StopKind) -> Result<bool, RootError> {
        Ok(match self {
            Child::Terminal { link, .. } => match kind {
                StopKind::Terminate => link.request_terminate(),
                StopKind::Interrupt => link.request_interrupt(),
            },
            Child::Pipes { job, .. } => {
                job.terminate_observed(match kind {
                    StopKind::Terminate => 1,
                    StopKind::Interrupt => shim_protocol::CONTROL_C_EXIT,
                })?;
                true
            }
        })
    }
    fn kill(&mut self) -> Result<(), RootError> {
        match self {
            Child::Terminal { child, .. } => child.kill().map_err(RootError::KillPty),
            Child::Pipes { job, .. } => job.terminate_observed(1).map_err(RootError::Job),
        }
    }
}
impl Drop for Control {
    fn drop(&mut self) {
        if self.signallable {
            let _killed = Root::kill(&mut self.child);
        }
    }
}

pub(in crate::tools::terminal) fn spawn(
    spec: &ExecSpec,
    observed_ms: Option<u64>,
) -> Result<Spawned, SpawnFailure> {
    let actual_cwd = std::fs::canonicalize(&spec.cwd)
        .map_err(|error| format!("terminal workdir is unreadable: {error}"))?;
    if actual_cwd != spec.cwd || !actual_cwd.is_dir() {
        return Err("terminal workdir changed after authorization".into());
    }
    let cwd = shell_cwd(&spec.cwd, spec.cmd_shell)
        .map_err(|error| SpawnFailure::caused_by(error.to_string(), error))?;
    let program = launch_path(&spec.program)
        .map_err(|error| SpawnFailure::caused_by(error.to_string(), error))?;
    let approved = spec.environment.msys_launch();
    let approved = approved.map(|(_, tail)| tail.to_owned());
    let quoted = || crate::tools::sandbox::msys::shell_tail(&spec.program, &spec.arguments);
    let mut launch = if spec.cmd_shell {
        // cmd /S removes the framing pair; preserve approved text verbatim.
        ShellLaunch::Line {
            program: program.clone().into_os_string(),
            tail: format!("/D /S /C \"{}\"", spec.command).into(),
        }
    } else if let Some(tail) = approved.or_else(quoted) {
        ShellLaunch::Line {
            program: program.clone().into_os_string(),
            tail: tail.into(),
        }
    } else {
        ShellLaunch::Exec {
            program: program.clone().into_os_string(),
            arguments: spec.arguments.iter().map(Into::into).collect(),
        }
    };
    let pending = match spec.environment.sandbox() {
        Some(plan) => Some(sandbox_launch(spec, plan, &cwd, &mut launch)?),
        None => None,
    };
    let start = Start {
        spec,
        program: &program,
        cwd: &cwd,
        launch: &launch,
        observed_ms,
    };
    let Started {
        child,
        readers,
        writer,
    } = if spec.tty {
        start.terminal()?
    } else {
        start.pipes()?
    };
    let mut spawned = Spawned {
        enforcement: if spec.environment.msys_executables().is_empty() {
            RealizedEnforcement::HarnessOnly
        } else {
            spec.environment.intended()
        },
        control: Arc::new(Mutex::new(Control {
            child,
            signallable: true,
            settling: None,
            stop: Stop::default(),
        })),
        readers,
        writer,
        armed: true,
    };
    if let Some(pending) = pending {
        let expected_pid = {
            let control = lock(&spawned.control);
            match &control.child {
                Child::Terminal { child, .. } => child.id(),
                Child::Pipes { child, .. } => child.id(),
            }
        };
        spawned.enforcement = tokio::runtime::Handle::current()
            .block_on(pending.finish(expected_pid))
            .map_err(|reason| failed_sandbox(&mut lock(&spawned.control), reason))?;
    }
    Ok(spawned)
}

/// Prepare the sandbox helper for `launch` and replace `launch` with the
/// helper's own invocation.
fn sandbox_launch(
    spec: &ExecSpec,
    plan: &crate::tools::sandbox::Plan,
    cwd: &Path,
    launch: &mut ShellLaunch,
) -> Result<crate::tools::sandbox::windows::Pending, SpawnFailure> {
    use crate::tools::sandbox::windows::quote;
    let line = match &*launch {
        ShellLaunch::Line { program, tail } => format!(
            "{} {}",
            quote(program).map_err(|error| SpawnFailure::caused_by(error.to_string(), error))?,
            tail.to_str().ok_or("sandbox source is not Unicode")?
        ),
        ShellLaunch::Exec { program, arguments } => {
            let mut line = quote(program)
                .map_err(|error| SpawnFailure::caused_by(error.to_string(), error))?;
            for argument in arguments {
                line.push(' ');
                line.push_str(
                    &quote(argument)
                        .map_err(|error| SpawnFailure::caused_by(error.to_string(), error))?,
                );
            }
            line
        }
    };
    let pending = crate::tools::sandbox::windows::prepare(
        plan,
        line,
        cwd.to_path_buf(),
        spec.environment.vars(),
        spec.environment.write_targets(),
        spec.timeout_ms,
    )
    .map_err(|error| SpawnFailure::caused_by(error.to_string(), error))?;
    *launch = ShellLaunch::Exec {
        program: std::env::current_exe()
            .map_err(|e| format!("sandbox helper unavailable: {e}"))?
            .into_os_string(),
        arguments: pending.arguments().into(),
    };
    Ok(pending)
}

/// The authorized launch of one terminal, before its child exists.
struct Start<'a> {
    spec: &'a ExecSpec,
    /// The requested shell's ordinary Win32 spelling.
    program: &'a Path,
    cwd: &'a Path,
    launch: &'a ShellLaunch,
    observed_ms: Option<u64>,
}

/// A started root with its I/O handles.
struct Started {
    child: Child,
    readers: Vec<Box<dyn Read + Send>>,
    writer: Box<dyn Write + Send>,
}

impl Start<'_> {
    /// Start the terminal shim as the pseudoconsole root.
    fn terminal(&self) -> Result<Started, SpawnFailure> {
        // This executable is the pseudoconsole root in shim mode. It is
        // resolved from the running image, never through PATH.
        let shim = std::env::current_exe()
            .map_err(|error| format!("terminal shim executable is unavailable: {error}"))?;
        let context = crate::tools::terminal::windows_diagnostics::Context::new(
            &shim,
            Some(self.program),
            self.cwd,
            self.observed_ms,
            "conpty-host",
        );
        let (pipe, link) =
            windows_shim::Link::listen(self.observed_ms, context.concurrent(), &context)?;
        let mut command = blocking::Command::new(&shim);
        command
            .env_clear()
            .args(windows_shim::arguments(&pipe, self.launch));
        if self.spec.environment.sandbox().is_some() {
            command
                .current_dir(broker_directory(&shim).map_err(|error| error.to_string())?)
                .envs(broker_environment());
        } else {
            command
                .current_dir(self.cwd)
                .envs(self.spec.environment.iter());
        }
        // Select the OS implementation explicitly; never load an adjacent DLL.
        let backend = ConPtyBackend::system()
            .map_err(|error| format!("system ConPTY is unavailable: {error}"))?;
        let options = SessionOptions::new()
            .backend(backend)
            .size(Size::try_new(100, 36).map_err(|error| error.to_string())?);
        let capture = windows_spawn::diagnostics::Capture::new();
        let parts = command
                .spawn_with(options)
                .map_err(|error| {
                    let detail = match error.io_error() {
                        Some(source) => format!("terminal spawn failed: {error}: {source}"),
                        None => format!("terminal spawn failed: {error}"),
                    };
                    // Spawn includes post-creation watcher registration. The
                    // public error cannot prove that no command effects ran.
                    let mut failure = if error.kind() == conpty_oxide::ErrorKind::Spawn {
                        SpawnFailure::uncertain(detail)
                    } else {
                        SpawnFailure::from(detail)
                    };
                    failure.diagnostic = Some(context.failure(
                        capture.failure(),
                        error.io_error().and_then(std::io::Error::raw_os_error),
                        serde_json::json!({"owner":"conpty-oxide","policy":"kill_on_close","membership":"private", "console_state":if error.kind() == conpty_oxide::ErrorKind::CreateConsole { "setup_failed" } else { "created" }, "adapter_stage":format!("{:?}",error.kind())}),
                    ));
                    failure
                })?
                .into_parts();
        Ok(Started {
            child: Child::Terminal {
                child: parts.child,
                controller: Some(parts.controller),
                link,
            },
            readers: vec![Box::new(parts.output)],
            writer: Box::new(parts.input),
        })
    }

    /// Start the command with pipes inside an observed cleanup job.
    fn pipes(&self) -> Result<Started, SpawnFailure> {
        let launched_program = match self.launch {
            ShellLaunch::Line { program, .. } | ShellLaunch::Exec { program, .. } => program,
        };
        let context = crate::tools::terminal::windows_diagnostics::Context::new(
            Path::new(launched_program),
            Some(self.program),
            self.cwd,
            self.observed_ms,
            "pipes",
        );
        let mut job = ConfirmedJob::create_observed(&context)?;
        if self.spec.environment.sandbox().is_some() {
            job.observe_msys();
        }
        let mut command = Command::new(launched_program);
        if self.spec.environment.sandbox().is_some() {
            command
                .current_dir(
                    broker_directory(Path::new(launched_program))
                        .map_err(|error| error.to_string())?,
                )
                .env_clear()
                .envs(broker_environment());
        } else {
            command
                .current_dir(self.cwd)
                .env_clear()
                .envs(self.spec.environment.iter());
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match self.launch {
            ShellLaunch::Line { tail, .. } => {
                command.raw_arg(tail);
            }
            ShellLaunch::Exec { arguments, .. } => {
                command.args(arguments);
            }
        }
        // Created suspended in the observed kill-on-close job before it
        // resumes: ordinary descendants cannot start outside cleanup.
        let mut child = job
            .spawn_tracked(&mut command, CreationFlags::NO_WINDOW, &context)
            .map_err(|failure| {
                if failure.effects_uncertain {
                    confirm_failed_start(&job, failure)
                } else {
                    failure
                }
            })?;
        drop(context);
        match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
            (Some(stdin), Some(stdout), Some(stderr)) => Ok(Started {
                child: Child::Pipes { child, job },
                readers: vec![Box::new(stdout), Box::new(stderr)],
                writer: Box::new(stdin),
            }),
            _ => Err(confirm_failed_start(
                &job,
                SpawnFailure::uncertain("terminal pipes were absent after spawn".into()),
            )),
        }
    }
}

/// A failed resume can leave a child in the private job. The job census
/// proves cleanup even when no child handle was returned to the caller.
fn confirm_failed_start(job: &ConfirmedJob, mut failure: SpawnFailure) -> SpawnFailure {
    match job.terminate_and_confirm(1) {
        Ok(()) => failure.cleanup_confirmed = true,
        Err(error) => failure.detail.push_str(&format!("; cleanup: {error}")),
    }
    failure
}

// Both cmd cwd and .NET Framework PowerShell executable paths need ordinary
// Win32 spelling. Keep the approved canonical identity and verify the spelling
// resolves to it before either the PTY shim or pipe child receives it.
pub(crate) fn launch_path(canonical: &Path) -> Result<PathBuf, LaunchPathError> {
    let path = ordinary_path(canonical)?;
    match std::fs::canonicalize(&path) {
        Ok(resolved) if resolved == canonical => {}
        Err(error) if crate::tools::terminal::shell_path::execution_alias(&path, &error) => {}
        Err(error) => {
            return Err(LaunchPathError::Unavailable {
                path,
                source: error,
            })
        }
        Ok(_) => return Err(LaunchPathError::IdentityChanged),
    }
    Ok(path)
}

fn ordinary_path(canonical: &Path) -> Result<PathBuf, LaunchPathError> {
    if !canonical.is_absolute() {
        return Err(LaunchPathError::NotAbsolute);
    }
    // DOS paths trim trailing dots/spaces. Rust may itself add a verbatim
    // prefix during filesystem operations, so refuse these spellings explicitly.
    if canonical.components().any(|part| matches!(part, Component::Normal(name)
        if name.encode_wide().last().is_some_and(|last| last == u16::from(b'.') || last == u16::from(b' ')))) {
        return Err(LaunchPathError::Ambiguous);
    }
    let wide: Vec<u16> = canonical.as_os_str().encode_wide().collect();
    let path = match canonical.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::VerbatimDisk(_) => PathBuf::from(std::ffi::OsString::from_wide(&wide[4..])),
            Prefix::VerbatimUNC(_, _) => {
                let mut unc = vec![u16::from(b'\\'), u16::from(b'\\')];
                unc.extend_from_slice(&wide[8..]);
                PathBuf::from(std::ffi::OsString::from_wide(&unc))
            }
            Prefix::Disk(_) | Prefix::UNC(_, _) => canonical.to_path_buf(),
            _ => return Err(LaunchPathError::UnsupportedPrefix),
        },
        _ => return Err(LaunchPathError::NotAbsolute),
    };
    Ok(path)
}

pub(crate) fn shell_cwd(canonical: &Path, cmd_shell: bool) -> Result<PathBuf, LaunchPathError> {
    if cmd_shell
        && !matches!(
            canonical.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
    {
        return Err(LaunchPathError::CmdRequiresDrive);
    }
    launch_path(canonical)
}

#[cfg(test)]
mod tests {
    use super::{
        launch_path, ordinary_path, shell_cwd, Child, Command, ConfirmedJob, Control,
        CreationFlags, Settling, Stdio, Stop, CONFIRM_BOUND,
    };
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    #[test]
    fn pipe_cleanup_settles_when_the_job_empties_at_the_deadline(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let system = std::env::var_os("SystemRoot").ok_or("SystemRoot missing")?;
        let cmd = PathBuf::from(system).join("System32/cmd.exe");
        let job = ConfirmedJob::create()?;
        let mut member = Command::new(&cmd);
        member
            .args(["/D", "/C", "set /p witness="])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut descendant = job.spawn(&mut member, CreationFlags::NO_WINDOW)?;
        let mut command = Command::new(&cmd);
        command.args(["/D", "/C", "exit /b 23"]);
        let mut child = job.spawn(&mut command, CreationFlags::NO_WINDOW)?;
        let root_deadline = tokio::time::Instant::now() + CONFIRM_BOUND;
        let code = loop {
            if let Some(status) = child.try_wait()? {
                break status.code().ok_or("root exited without an exit code")?;
            }
            if tokio::time::Instant::now() >= root_deadline {
                return Err("root did not exit".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(code, 23);
        assert!(
            descendant.try_wait()?.is_none(),
            "owned descendant exited too early"
        );
        assert!(job.active_observed()? > 0);
        let mut control = Control {
            child: Child::Pipes { child, job },
            signallable: true,
            settling: Some(Settling {
                code: u32::try_from(code)?,
                deadline: tokio::time::Instant::now() + CONFIRM_BOUND,
                failure: None,
            }),
            stop: Stop::default(),
        };
        assert!(
            control.poll()?.is_none(),
            "exit was published with a live job member"
        );

        let Child::Pipes { job, .. } = &control.child else {
            return Err("pipe control changed child type".into());
        };
        job.terminate_and_confirm(1)?;
        control
            .settling
            .as_mut()
            .ok_or("exit was not pending")?
            .deadline = tokio::time::Instant::now();
        let observed = control.poll()?;
        assert!(matches!(observed, Some((23, None))), "{observed:?}");
        Ok(())
    }

    #[test]
    fn verbatim_drive_and_unc_spellings_keep_their_windows_roots() -> Result<(), String> {
        for (given, expected) in [
            (
                r"\\?\C:\Windows\powershell.exe",
                r"C:\Windows\powershell.exe",
            ),
            (
                r"\\?\UNC\server\share\shell.exe",
                r"\\server\share\shell.exe",
            ),
        ] {
            assert_eq!(
                ordinary_path(Path::new(given)).map_err(|error| error.to_string())?,
                Path::new(expected)
            );
        }
        assert!(ordinary_path(Path::new(r"\\.\device")).is_err());
        assert!(ordinary_path(Path::new(r"C:relative")).is_err());
        assert!(ordinary_path(Path::new(r"\\?\C:\trailing.\shell.exe")).is_err());
        assert!(ordinary_path(Path::new(r"\\?\C:\trailing \shell.exe")).is_err());
        Ok(())
    }

    #[test]
    fn the_native_powershell_program_round_trips_without_its_verbatim_prefix() -> Result<(), String>
    {
        let root = std::env::var_os("SystemRoot").ok_or("SystemRoot missing")?;
        let canonical = std::fs::canonicalize(
            std::path::PathBuf::from(root).join("System32/WindowsPowerShell/v1.0/powershell.exe"),
        )
        .map_err(|error| error.to_string())?;
        let launched = launch_path(&canonical).map_err(|error| error.to_string())?;
        assert!(!launched.to_string_lossy().starts_with(r"\\?\"));
        assert_eq!(
            std::fs::canonicalize(&launched).map_err(|error| error.to_string())?,
            canonical
        );
        Ok(())
    }

    #[test]
    fn cmd_refuses_unc_and_drive_relative_workdirs_before_accessing_them() {
        for cwd in [
            r"\\server\share\work",
            r"\\?\UNC\server\share\work",
            r"C:relative",
        ] {
            assert!(shell_cwd(Path::new(cwd), true).is_err(), "{cwd}");
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum ControlError {
    #[error("terminal process has already exited")]
    AlreadyExited,
    #[error("send terminal control characters through stdin")]
    UseStdin,
    #[error("terminal job interruption failed: {0}")]
    Interrupt(#[source] crate::process_control::ShellCleanupError),
    #[error("{0}")]
    Stop(#[source] StopError<RootError>),
}

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum RootError {
    #[error("terminal exit has no code")]
    NoExitCode,
    #[error("terminal exit observation failed: {0}")]
    Observe(#[source] std::io::Error),
    #[error("terminal exit observation failed: {0}")]
    ObservePty(#[source] conpty_oxide::Error),
    #[error("terminal kill failed: {0}")]
    KillPty(#[source] conpty_oxide::Error),
    #[error("{0}")]
    Job(#[from] crate::process_control::ShellCleanupError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum LaunchPathError {
    #[error("terminal launch path {path:?} is unavailable: {source}")]
    Unavailable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("terminal launch spelling changed its authorized identity")]
    IdentityChanged,
    #[error("terminal launch path must be an absolute Windows path")]
    NotAbsolute,
    #[error("terminal launch path has an ambiguous DOS spelling")]
    Ambiguous,
    #[error("terminal launch requires a drive-letter or UNC path")]
    UnsupportedPrefix,
    #[error("cmd.exe requires a drive-letter workdir; select PowerShell for UNC paths")]
    CmdRequiresDrive,
}
