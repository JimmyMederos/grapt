//! The server executable's entry point: verb dispatch over the product composition.
use std::io;
use std::path::PathBuf;

use crate::command::{parse, Command};
use crate::receipt::{refuse, refuse_as, LaunchReceipt};
use crate::{cleanup_command, compose, handover, installation, retire_service, startup};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Runs the server's command line and exits the process with the command's status.
pub fn run() {
    // Helpers run before anything else: no runtime, guard or profile read.
    let raw: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(code) = crate::helper::dispatch_helper(&raw) {
        std::process::exit(code);
    }
    let args: Vec<String> = match raw
        .into_iter()
        .map(std::ffi::OsString::into_string)
        .collect::<Result<_, _>>()
    {
        Ok(args) => args,
        Err(_) => std::process::exit(refuse(
            "command arguments must be valid Unicode; replace the non-Unicode argument and retry",
        )),
    };
    if let Some(code) = dispatch_profile_independent(&args) {
        std::process::exit(code);
    }
    if args.first().is_some_and(|verb| {
        matches!(
            verb.as_str(),
            "serve" | "serve-service" | "serve-terminal" | "serve-connections" | "handover"
        )
    }) {
        if let Err(error) = grapt_service::launcher_environment::require_unbound() {
            std::process::exit(refuse(error));
        }
    }
    let _prefix_guard = match installation::guard() {
        Ok(guard) => guard,
        Err(error) => std::process::exit(refuse(&error.to_string())),
    };
    let code = match parse(&args) {
        Ok(command) => dispatch_command(command),
        Err(error) => refuse(&error.to_string()),
    };
    std::process::exit(code);
}

fn dispatch_profile_independent(args: &[String]) -> Option<i32> {
    if args == ["init-profile", "--help"] || args == ["init-profile", "-h"] {
        println!("{}", crate::command::INIT_PROFILE_HELP);
        return Some(0);
    }
    if args.len() == 2 && args[0] == "serve" && matches!(args[1].as_str(), "--help" | "-h") {
        println!("{}", crate::command::USAGE);
        return Some(0);
    }
    if args.first().is_some_and(|verb| verb == "sandbox-policy") {
        let code = match crate::tool_entry::sandbox_policy_preflight(&args[1..]) {
            Ok(report) => {
                println!("{report}");
                0
            }
            Err(reason) => refuse_as(
                "grapt.sandbox-policy.v1",
                "sandbox policy",
                &reason.to_string(),
            ),
        };
        return Some(code);
    }
    if args.first().is_some_and(|verb| verb == "serve-ephemeral") {
        return Some(serve_ephemeral(args));
    }
    if args.first().is_some_and(|verb| verb == "cleanup-sessions") {
        if args.len() == 2 && matches!(args[1].as_str(), "--help" | "-h") {
            println!("{}", cleanup_command::HELP);
            return Some(0);
        }
        let code = match grapt_service::launcher_environment::require_unbound()
            .map_err(str::to_owned)
            .and_then(|()| cleanup_command::run(&args[1..]).map_err(|error| error.to_string()))
        {
            Ok(report) => {
                println!("{report}");
                0
            }
            Err(reason) => refuse_as("grapt.session-retention.v1", "session cleanup", &reason),
        };
        return Some(code);
    }
    if args.first().is_some_and(|verb| verb == "retire-service") {
        if args.len() == 2 && matches!(args[1].as_str(), "--help" | "-h") {
            println!("{}", retire_service::HELP);
            return Some(0);
        }
        let code = match grapt_service::launcher_environment::require_unbound()
            .map_err(str::to_owned)
            .and_then(|()| retire_service::run(&args[1..]).map_err(|error| error.to_string()))
        {
            Ok(receipt) => {
                println!("{receipt}");
                0
            }
            Err(reason) => refuse_as(
                retire_service::RETIREMENT_SCHEMA,
                "service retirement",
                &reason,
            ),
        };
        return Some(code);
    }
    if args == ["check-models"] {
        use crate::connection_setup::first_use::ModelCheckError;
        let code = match crate::connection_setup::first_use::check_chatgpt_models(
            &mut io::stdin().lock(),
        ) {
            Ok(()) => 0,
            Err(
                ModelCheckError::Read(_)
                | ModelCheckError::InputBound
                | ModelCheckError::Decode(_)
                | ModelCheckError::EncodeSnapshot(_)
                | ModelCheckError::SnapshotBound
                | ModelCheckError::Inventory(_)
                | ModelCheckError::ModelNotIssuable
                | ModelCheckError::MissingContextLimit,
            ) => refuse(
                "the account model listing or public catalog is incompatible; nothing was created",
            ),
        };
        return Some(code);
    }
    if args
        .first()
        .is_some_and(|argument| argument == "check-profile")
    {
        let code = match installation::check(args) {
            Ok(()) => {
                println!("profile is readable by this build");
                0
            }
            Err(error) => refuse(&error.to_string()),
        };
        return Some(code);
    }
    None
}

fn serve_ephemeral(args: &[String]) -> i32 {
    // This dispatch precedes installation/profile guards and ordinary
    // service admission. A volatile run must never acquire either.
    let result = if args.len() == 3 && args[1] == "--service" {
        grapt_service::launcher_environment::require_unbound()
            .map_err(str::to_owned)
            .and_then(|()| {
                compose::ephemeral::run(std::path::Path::new(&args[2]))
                    .map_err(|error| error.to_string())
            })
    } else {
        Err("serve-ephemeral requires --service <read-only-provider-profile>".into())
    };
    match result {
        Ok(()) => 0,
        Err(reason) => {
            // Readiness stdout is a private, single-line protocol. Refusals
            // must not resemble a readiness record or print its credential.
            grapt_extensions::server_log::error(format_args!(
                "ephemeral service refused: {reason}"
            ));
            2
        }
    }
}

fn dispatch_command(command: Command) -> i32 {
    match command {
        Command::Usage {
            service_root,
            session,
            prices,
        } => {
            let artifacts = crate::production_backing::accounting_artifacts(&service_root);
            match grapt_engine::usage_accounting::run(
                &service_root,
                &session,
                prices.as_deref(),
                artifacts,
            ) {
                Ok(report) => {
                    println!("{report}");
                    0
                }
                Err(error) => refuse_as(
                    "secode.session-accounting.v1",
                    "session accounting",
                    &error.to_string(),
                ),
            }
        }
        Command::InitEmptyProfile { service_root } => {
            match crate::connection_setup::first_use::initialize_empty_profile(&service_root) {
                Ok(receipt) => {
                    println!("{receipt}");
                    0
                }
                Err(error) => refuse(&error.to_string()),
            }
        }
        Command::InitProfile {
            service_root,
            source,
        } => match crate::connection_setup::first_use::initialize_profile(&service_root, &source) {
            Ok(receipt) => {
                println!("{receipt}");
                0
            }
            Err(error) => refuse(&error.to_string()),
        },
        Command::Version => {
            #[cfg(feature = "loopback-provider-testkit")]
            println!("{VERSION} (testkit/fixture: loopback-provider-testkit)");
            #[cfg(not(feature = "loopback-provider-testkit"))]
            println!("{VERSION}");
            0
        }
        Command::Startup {
            service_root,
            slot,
            environment,
            instance,
        } => inspect_startup(&service_root, &slot, &environment, &instance),
        Command::Handover {
            service_root,
            run_root,
            run_id,
            engine_version,
        } => match handover_request(&service_root, run_root, &run_id, engine_version) {
            Ok(request) => report_launch(compose::serve_after_handover(&service_root, request)),
            Err(error) => refuse(&error.to_string()),
        },
        Command::ServeConnections { service_root } => {
            match compose::run_connections(&service_root) {
                Ok(_) => 0,
                Err(error) => refuse(&error.to_string()),
            }
        }
        Command::ServeTerminal {
            service_root,
            approval,
            notify_ready,
        } => report_launch(approved_terminal(
            &service_root,
            approval.as_deref(),
            notify_ready,
        )),
        Command::ServeService {
            service_root,
            external_host,
        } => report_launch(if external_host {
            compose::external_host::run(&service_root)
        } else {
            compose::run_service(&service_root)
        }),
        Command::Serve { service_root } => report_launch(compose::run(&service_root)),
        Command::ToolchainActivate { root, target, pin } => activate_toolchain(root, target, pin),
    }
}

fn inspect_startup(
    service_root: &std::path::Path,
    slot: &str,
    environment: &str,
    instance: &str,
) -> i32 {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => match runtime.block_on(startup::StartupSnapshot::inspect(
            service_root,
            slot,
            environment,
            instance,
        )) {
            Ok((generation, instance)) => {
                println!(
                    "{}",
                    serde_json::json!({"schema":"grapt.product.startup.v1", "generation":generation, "instance":instance})
                );
                0
            }
            Err(error) => refuse(&error.to_string()),
        },
        Err(error) => refuse(&format!("startup observer runtime failed: {error}")),
    }
}

fn report_launch(result: Result<LaunchReceipt, compose::ProductRefusal>) -> i32 {
    match result {
        Ok(receipt) => match receipt.encoded() {
            Ok(encoded) => {
                println!("{encoded}");
                0
            }
            Err(error) => refuse(&format!("launch receipt encoding failed: {error}")),
        },
        Err(error) => refuse(&error.to_string()),
    }
}

fn activate_toolchain(
    root: PathBuf,
    target: grapt_tools::toolchain::TargetTriple,
    pin: PathBuf,
) -> i32 {
    let clock = grapt_store::SystemClock;
    let source = grapt_tools::toolchain::FileSource::new(root.clone());
    let request = grapt_tools::toolchain::ActivationRequest {
        root,
        pin,
        target,
        platform: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        clock: &clock,
        source: &source,
    };
    match grapt_tools::toolchain::activate(&request) {
        Ok(receipt) => {
            println!("{}", receipt.json());
            0
        }
        Err(refusal) => {
            println!("{}", refusal.receipt_json());
            grapt_extensions::server_log::error(format_args!(
                "toolchain activation refused: {refusal}"
            ));
            2
        }
    }
}

/// Build the handover request, refusing invalid inputs before anything runs.
///
/// The source is the installation's own database rather than a supplied path:
/// a handover that could be pointed at some other file would be a different
/// operation wearing this one's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
enum HandoverInputError {
    #[error(
        "--engine-version must be non-empty: it is stamped durably into the migrated \
         database and identifies the binary that did it"
    )]
    EmptyEngineVersion,
    #[error("--run-id must be non-empty")]
    EmptyRunId,
}

fn handover_request(
    service_root: &std::path::Path,
    run_root: PathBuf,
    run_id: &str,
    engine_version: String,
) -> Result<handover::HandoverRequest, HandoverInputError> {
    if engine_version.trim().is_empty() {
        return Err(HandoverInputError::EmptyEngineVersion);
    }
    Ok(handover::HandoverRequest {
        service_root: service_root.to_path_buf(),
        run_root,
        source: service_root.join("database.sqlite3"),
        run_id: grapt_types::MigrationId::new(run_id).ok_or(HandoverInputError::EmptyRunId)?,
        engine_version,
        // Thirty observations at 100ms: three seconds for an incumbent that is
        // already going down, and a bounded refusal for one that is not.
        retirement_attempts: 30,
        retirement_interval: std::time::Duration::from_millis(100),
    })
}

fn approved_terminal(
    service_root: &std::path::Path,
    approval: Option<&str>,
    notify_ready: bool,
) -> Result<LaunchReceipt, compose::ProductRefusal> {
    if let Some(encoded) = approval {
        let root = install_approval(service_root, encoded)
            .map_err(|error| compose::ProductRefusal::Input(error.to_string()))?;
        compose::run_terminal(&root, notify_ready)
    } else {
        compose::run_terminal(service_root, notify_ready)
    }
}

/// Install the profile trust decision `encoded` for `service_root`. Every
/// consumer then uses exactly the canonical root the decision covers, which
/// this returns.
pub(crate) fn install_approval(
    service_root: &std::path::Path,
    encoded: &str,
) -> Result<std::path::PathBuf, grapt_platform::profile_configuration::ProfileApprovalError> {
    use grapt_platform::profile_configuration::{install, ProfileApproval};
    let decision = ProfileApproval::decode(encoded)?;
    install(service_root, &decision)?;
    Ok(decision.canonical().to_path_buf())
}
