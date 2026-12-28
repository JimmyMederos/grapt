//! Public command executor and process orchestration seams.

use std::io;

use crate::command::ConnectionChoice;
use crate::execution::Execution;
use crate::host::{Host, StartPurpose};
use crate::{
    ApiClient, ChildLiveness, CliCommand, CliLimits, ClientCredential, ClientEndpoint,
    CommandFailure, ExitClass, OutputMode, Runner, ServiceDiscovery, SessionSelector,
};

mod acp;
mod connection_client;
mod connections;
mod documents;
mod ephemeral;
mod inputs;
mod launch;
mod login;
mod lossy_stderr;
mod mcp;
mod memory;
mod output;
mod plugin;
mod prompt_run;
mod reap;
mod session;
mod signals;

pub use launch::launch;
use launch::{launched, service};
pub use output::command_error_exit;
use output::{
    diagnostic_exit, emit, emit_service, output_failure, output_sink, print_text, receipt_exit,
    remote, run_error_exit, version_text, USAGE,
};
pub use prompt_run::run_with_cancellation;
#[cfg(windows)]
use reap::listed_child_wait;
use reap::{bound_reap, reap_embedded_failure, reap_failed_launch, ChildResidue};
use signals::termination_signal;

pub async fn execute(command: CliCommand) -> u8 {
    execute_with(command, &Host::standalone()).await
}

/// As [`execute`], with `host` serving what the standalone CLI would start
/// as a child process.
pub async fn execute_with(command: CliCommand, host: &Host) -> u8 {
    dispatch(command, host).resolve().await
}

pub(crate) fn dispatch(command: CliCommand, host: &Host) -> Execution<'_, u8> {
    let limits = CliLimits::of_process();
    match command {
        CliCommand::Documents(command) => Execution::deferred(documents::execute(command, limits)),
        CliCommand::Mcp(command) => Execution::deferred(mcp::execute(command, limits)),
        CliCommand::Memory(command) => {
            Execution::deferred(memory::execute(command, limits, host.clone()))
        }
        CliCommand::Plugin(command) => Execution::deferred(plugin::execute(command, limits, host)),
        CliCommand::Import(command) => Execution::deferred(import(command, limits)),
        CliCommand::FocusedHelp(topic) => Execution::Ready(print_text(topic.text(), limits)),
        CliCommand::Help => Execution::Ready(print_text(USAGE, limits)),
        CliCommand::Doctor { json } => Execution::deferred(doctor(json, limits, host)),
        CliCommand::Completions(shell) => Execution::Ready(print_text(&shell.script(), limits)),
        CliCommand::Version => Execution::Ready(print_text(&version_text(), limits)),
        CliCommand::SessionProvision(command) => Execution::deferred(provision_seat(command)),
        CliCommand::Connections(command) => {
            Execution::deferred(connections::execute(command, limits, host))
        }
        CliCommand::SessionRename {
            connection,
            session,
            title,
        } => Execution::deferred(session::rename(connection, session, title, limits, host)),
        CliCommand::Service {
            action,
            service_root,
            product_binary,
        } => Execution::deferred(service(action, service_root, product_binary, limits)),
        CliCommand::ServiceStatus {
            service_root,
            output,
        } => Execution::deferred(service_status(service_root, output, limits)),
        CliCommand::Launch {
            service_root,
            product_binary,
            output,
        } => Execution::deferred(launch(service_root, product_binary, output, limits)),
        CliCommand::Attach {
            connection,
            selector,
            output,
        } => Execution::deferred(attach(connection, selector, output, limits, host)),
        run @ CliCommand::Run { .. } => {
            Execution::deferred(prompt_run::execute_command(run, limits, host))
        }
        CliCommand::Acp { connection } => {
            Execution::deferred(acp::execute(connection, limits, host))
        }
    }
}

async fn doctor(json: bool, limits: CliLimits, host: &Host) -> u8 {
    let Ok((profile, build)) = tokio::task::spawn_blocking(|| {
        (
            crate::command::terminal::user_profile(|name| std::env::var_os(name)),
            crate::build_identity::of_running_binary().to_string(),
        )
    })
    .await
    else {
        eprintln!("grapt: diagnostic worker failed");
        return ExitClass::Child.code();
    };
    let Some(checks) = host.doctor(profile) else {
        eprintln!("grapt: run doctor with the installed grapt executable");
        return ExitClass::Refused.code();
    };
    let checks = match checks.await {
        Ok(checks) => checks,
        Err(failure) => {
            eprintln!("grapt: {}", failure.message);
            return failure.class.code();
        }
    };
    let healthy = checks.healthy;
    let text = match crate::doctor::render(checks, build, json) {
        Ok(text) => text,
        Err(_) => {
            eprintln!("grapt: diagnostic report cannot be encoded");
            return ExitClass::Output.code();
        }
    };
    let exit = print_text(&text, limits);
    if exit == 0 && !healthy {
        ExitClass::Refused.code()
    } else {
        exit
    }
}

/// Run one import and report its rows, cancelled by a termination signal.
async fn import(command: crate::command::import::ImportCommand, limits: CliLimits) -> u8 {
    let result = tokio::select! {
        result = crate::migration::run_typed(command, limits) => result,
        _signal = termination_signal() => return ExitClass::Cancelled.code(),
    };
    let (class, rows) = match result {
        Ok(rows) => (ExitClass::Success, rows),
        Err(error) => (error.exit_class(), vec![format!("grapt: {error}")]),
    };
    for row in rows {
        let diagnostic = class != ExitClass::Success || row.starts_with("refused ");
        let emitted = tokio::select! {
            result = emit(row, diagnostic, limits) => result,
            _signal = termination_signal() => return ExitClass::Cancelled.code(),
        };
        if emitted.is_err() {
            return ExitClass::Output.code();
        }
    }
    class.code()
}

/// Provision a seat: its config selector, then the configured service, then
/// the capability on stdin.
async fn provision_seat(mut command: crate::seat::ProvisionCommand) -> u8 {
    let result = async {
        command.select_config()?;
        let client = connect(ConnectionChoice::Discover { service_root: command.service_root().to_path_buf() }, CliLimits::production())
            .await.map_err(|(class, message)| CommandFailure::new(class, format!("service {} is unavailable: {message}; start the configured service before launching this seat", command.service_root().display())))?;
        command.provision_from_stdin(&client).await
    }.await;
    match result {
        Ok(()) => {
            println!("provisioned {}", command.session());
            0
        }
        Err(error) => {
            eprintln!("grapt: seat {}: {error}", command.session());
            error.exit_class().code()
        }
    }
}

async fn attach(
    connection: ConnectionChoice,
    selector: SessionSelector,
    output: OutputMode,
    limits: CliLimits,
    host: &Host,
) -> u8 {
    let mut sink = output_sink(output, limits);
    match connect_with(connection, limits, host).await {
        Ok(client) => match Runner::new(client).attach(selector, &mut sink).await {
            Ok(receipt) => receipt_exit(&mut sink, &receipt),
            Err(error) => diagnostic_exit(&mut sink, error.exit_class(), &error),
        },
        Err(error) => diagnostic_exit(&mut sink, error.exit_class(), &error),
    }
}

async fn service_status(
    service_root: std::path::PathBuf,
    output: OutputMode,
    limits: CliLimits,
) -> u8 {
    let mut sink = output_sink(output, limits);
    match ServiceDiscovery::try_new(service_root, env!("CARGO_PKG_VERSION")) {
        Ok(discovery) => match discovery.discover().await {
            Ok(service) => match emit_service(&mut sink, &service, "ready") {
                Ok(()) => ExitClass::Success.code(),
                Err(error) => output_failure(&mut sink, error),
            },
            Err(error) => diagnostic_exit(&mut sink, ExitClass::Discovery, &error),
        },
        Err(error) => diagnostic_exit(&mut sink, ExitClass::Discovery, &error),
    }
}

pub async fn connect(
    connection: ConnectionChoice,
    limits: CliLimits,
) -> Result<ApiClient, (ExitClass, String)> {
    connect_with(connection, limits, &Host::standalone())
        .await
        .map_err(CommandFailure::into_exit_message)
}

/// As [`connect`]; a service this command would start is offered to `host`
/// first. Remote and discovered services are reached as they always are.
pub(crate) async fn connect_with(
    connection: ConnectionChoice,
    limits: CliLimits,
    host: &Host,
) -> Result<ApiClient, CommandFailure> {
    connect_with_compiler(connection, limits, host, None).await
}

pub(crate) async fn connect_with_compiler(
    connection: ConnectionChoice,
    limits: CliLimits,
    host: &Host,
    context_compiler: Option<grapt_types::request_cache::ContextCompilerMode>,
) -> Result<ApiClient, CommandFailure> {
    match connection {
        ConnectionChoice::Discover { service_root } => {
            let discovery = ServiceDiscovery::try_new(service_root, env!("CARGO_PKG_VERSION"))
                .map_err(|error| CommandFailure::caused_by(ExitClass::Discovery, error))?;
            let service = discovery
                .discover()
                .await
                .map_err(|error| CommandFailure::caused_by(ExitClass::Discovery, error))?;
            ApiClient::from_discovered(&service, limits)
                .map_err(|error| CommandFailure::caused_by(ExitClass::Protocol, error))
        }
        ConnectionChoice::Remote {
            endpoint,
            credential_file,
        } => {
            let endpoint = ClientEndpoint::remote(&endpoint)
                .map_err(|error| CommandFailure::caused_by(ExitClass::Protocol, error))?;
            let credential = ClientCredential::read(&credential_file)
                .map_err(|error| CommandFailure::caused_by(ExitClass::Discovery, error))?;
            ApiClient::remote(endpoint, &credential, limits)
                .map_err(|error| CommandFailure::caused_by(ExitClass::Protocol, error))
        }
        ConnectionChoice::Embedded {
            product_binary,
            service_root,
        } => {
            command_service_with(
                Some(product_binary),
                service_root,
                limits,
                host,
                context_compiler,
            )
            .await
        }
        ConnectionChoice::DefaultProfile => connection_client::default_profile(limits, host).await,
    }
}

pub async fn embedded_client(
    product_binary: std::path::PathBuf,
    service_root: std::path::PathBuf,
    limits: CliLimits,
) -> Result<ApiClient, CommandFailure> {
    command_service(
        Some(product_binary),
        service_root,
        limits,
        &Host::standalone(),
    )
    .await
}

/// A command's own service for `service_root`, after its ChatGPT sign-in is
/// renewed: the host's, or else a child of `product`, the installed product
/// when the command named none.
pub(crate) async fn command_service(
    product: Option<std::path::PathBuf>,
    service_root: std::path::PathBuf,
    limits: CliLimits,
    host: &Host,
) -> Result<ApiClient, CommandFailure> {
    command_service_with(product, service_root, limits, host, None).await
}

async fn command_service_with(
    product: Option<std::path::PathBuf>,
    service_root: std::path::PathBuf,
    limits: CliLimits,
    host: &Host,
    context_compiler: Option<grapt_types::request_cache::ContextCompilerMode>,
) -> Result<ApiClient, CommandFailure> {
    crate::client::chatgpt::renew_before_start(&service_root)
        .await
        .map_err(|error| CommandFailure::caused_by(ExitClass::Discovery, error))?;
    if context_compiler.is_none() {
        let purpose = StartPurpose::Command;
        let hosted = host
            .start_service(service_root.clone(), product.clone(), purpose)
            .await;
        if let Some(hosted) = hosted {
            return hosted.map_err(CommandFailure::from);
        }
    }
    let product = match product {
        Some(product) => product,
        None => connection_client::product_binary(host)?,
    };
    embedded_client_mode_with(
        product,
        service_root.clone(),
        limits,
        "serve-terminal",
        true,
        context_compiler,
    )
    .await
    .map_err(|error| {
        let message = crate::server_log::failure(&service_root, error.to_string());
        error.with_message(message)
    })
}

async fn embedded_client_mode(
    product_binary: std::path::PathBuf,
    service_root: std::path::PathBuf,
    limits: CliLimits,
    verb: &'static str,
    log: bool,
) -> Result<ApiClient, CommandFailure> {
    embedded_client_mode_with(product_binary, service_root, limits, verb, log, None).await
}

/// The child validates inherited settings, but it cannot see an invalid
/// ambient value once a per-run override has replaced it.
fn forward_request_overrides(
    launch: &mut tokio::process::Command,
    lens: Option<grapt_types::tool_lens::LensSelection>,
    compiler: Option<grapt_types::request_cache::ContextCompilerMode>,
) -> Result<(), CommandFailure> {
    use grapt_types::request_cache::{
        ContextCompilerMode, InvalidContextCompilerMode, CONTEXT_COMPILER_ENV,
    };
    use grapt_types::tool_lens::{InvalidLensSelection, LensSelection, TOOL_LENS_ENV};
    if let Some(selection) = lens {
        if let Some(raw) = std::env::var_os(TOOL_LENS_ENV) {
            raw.to_str()
                .ok_or(InvalidLensSelection)
                .and_then(str::parse::<LensSelection>)
                .map_err(|error| {
                    CommandFailure::caused_by(ExitClass::Usage, error).context(TOOL_LENS_ENV)
                })?;
        }
        launch.env(TOOL_LENS_ENV, selection.as_str());
    }
    if let Some(mode) = compiler {
        if let Some(raw) = std::env::var_os(CONTEXT_COMPILER_ENV) {
            raw.to_str()
                .ok_or(InvalidContextCompilerMode)
                .and_then(ContextCompilerMode::parse_setting)
                .map_err(|error| {
                    CommandFailure::caused_by(ExitClass::Usage, error).context(CONTEXT_COMPILER_ENV)
                })?;
        }
        launch.env(CONTEXT_COMPILER_ENV, mode.as_str());
    }
    Ok(())
}

async fn embedded_client_mode_with(
    product_binary: std::path::PathBuf,
    service_root: std::path::PathBuf,
    limits: CliLimits,
    verb: &'static str,
    log: bool,
    context_compiler: Option<grapt_types::request_cache::ContextCompilerMode>,
) -> Result<ApiClient, CommandFailure> {
    let stderr = if log {
        std::process::Stdio::from(crate::server_log::open(&service_root).map_err(|error| {
            CommandFailure::caused_by(ExitClass::Child, error)
                .context("server log cannot be opened")
        })?)
    } else {
        // The service creates this profile, so no log exists yet.
        std::process::Stdio::piped()
    };
    let server = crate::installation::server_launch(&product_binary)
        .map_err(|error| CommandFailure::caused_by(ExitClass::Child, error))?;
    let migration = crate::discovery::MigrationLaunch::mint()
        .map_err(|error| CommandFailure::caused_by(ExitClass::Child, error))?;
    let mut launch = tokio::process::Command::new(server.binary());
    crate::stateengine_runtime::prepare_service(launch.as_std_mut());
    forward_request_overrides(&mut launch, None, context_compiler)?;
    let mut child = launch
        .env(migration.name(), migration.as_str())
        .arg(verb)
        .arg("--service")
        .arg(&service_root)
        // The product serves only `--port 0`: it binds and publishes its own port.
        .arg("--port")
        .arg("0")
        // The existing terminal lifetime observes EOF when this parent dies.
        // Retain the write end in the owned child until shutdown starts.
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(stderr)
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            CommandFailure::caused_by(ExitClass::Child, error).context("child launch failed")
        })?;
    let startup = child
        .stderr
        .take()
        .map(crate::startup_stderr::StartupStderr::capture);
    let child_pid = child.id().ok_or_else(|| {
        CommandFailure::new(
            ExitClass::Child,
            "embedded child has no process identity".to_owned(),
        )
    })?;
    let profile = service_root.clone();
    let discovery = ServiceDiscovery::try_new(service_root, env!("CARGO_PKG_VERSION"))
        .map_err(|error| CommandFailure::caused_by(ExitClass::Discovery, error))?;
    let child_alive = || match child.try_wait() {
        Ok(Some(status)) => {
            ChildLiveness::Exited(format!("embedded child exited before readiness: {status}"))
        }
        Ok(None) => ChildLiveness::Alive,
        Err(error) => ChildLiveness::StatusFailed(format!("embedded child status failed: {error}")),
    };
    let ready = discovery
        .await_child_readiness(child_pid, child_alive, Some(&migration))
        .await;
    let launched = launched(ready, child, child_pid, limits).await;
    // A ready child holds its own shared guard, and a refused one has been
    // reaped: only then is ours released, so no activation passes between.
    drop(server);
    match (launched, startup) {
        (Ok(client), Some(startup)) => {
            client.keep_stderr(startup.into_log(&profile));
            Ok(client)
        }
        (Err(error), Some(startup)) => {
            let message = startup.refusal(error.to_string()).await;
            Err(error.with_message(message))
        }
        (launched, None) => launched,
    }
}

/// The product `start_service` launches as the service owner. It outlives the
/// CLI, so it must not hold anything the CLI's caller waits on. A failed
/// launch kills and reaps it before refusing.
enum ServiceOwner {
    /// Spawned with an explicit handle list: a std spawn on Windows hands the
    /// child every inheritable handle of the CLI, including a pipe its caller
    /// is reading, and the caller would wait until the service exits.
    #[cfg(windows)]
    Listed(windows_spawn::Child),
    #[cfg(not(windows))]
    Std(tokio::process::Child),
}

impl ServiceOwner {
    fn id(&self) -> Option<u32> {
        match self {
            #[cfg(windows)]
            Self::Listed(child) => Some(child.id()),
            #[cfg(not(windows))]
            Self::Std(child) => child.id(),
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        match self {
            #[cfg(windows)]
            Self::Listed(child) => child.try_wait(),
            #[cfg(not(windows))]
            Self::Std(child) => child.try_wait(),
        }
    }

    /// Kill and reap this owner's exact child within [`reap::CLEANUP_REAP_BOUND`],
    /// by its own handle only (no pid scan or process group). A child that
    /// outlives the bound is reported by name.
    async fn reap(self) -> Result<std::process::ExitStatus, ChildResidue> {
        let pid = self.id();
        match self {
            #[cfg(windows)]
            Self::Listed(mut child) => {
                let kill_error = child.kill().err();
                bound_reap(pid, kill_error, listed_child_wait(&mut child)).await
            }
            #[cfg(not(windows))]
            Self::Std(mut child) => {
                let kill_error = child.start_kill().err();
                bound_reap(pid, kill_error, child.wait()).await
            }
        }
    }
}
