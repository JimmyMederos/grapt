//! Thin product-wiring adapter over `grapt-sandbox`.
//!
//! Supplies catalog sources, instruction file names, process entropy, and
//! settle bounds to the consolidated sandbox implementation in `grapt-sandbox`.

use std::path::Path;

use grapt_config::ConfigValue;
use grapt_extensions::{user_owned, CatalogEnvironment, CatalogSources};

use crate::instructions::INSTRUCTION_FILES;

pub(crate) mod msys;
mod preflight;

pub(crate) use grapt_sandbox::plan::{CommandEnd, Plan, PrivatePaths, SandboxConfigError};
#[cfg(any(windows, test))]
use grapt_sandbox::receipt::failure_value;
#[cfg(not(any(windows, target_os = "linux")))]
pub(super) use grapt_sandbox::receipt::unsupported_platform_refusal;
#[cfg(any(windows, target_os = "linux"))]
pub(super) use grapt_sandbox::receipt::StartFailure;
pub(crate) use grapt_sandbox::receipt::{
    command_text, project as project_receipt, receipt, CommandTextError, ReceiptError,
};
pub(super) use grapt_sandbox::receipt::{degraded, failure, refusal, value, Receipt};
pub(crate) use preflight::run as preflight;

/// Why sandbox enablement could not be read from configuration.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EnablementError {
    #[error("{0}")]
    Catalog(grapt_extensions::CatalogError),
    #[error("{0}")]
    Config(#[from] SandboxConfigError),
}

pub(crate) fn windows_enabled(root: &Path, service: &Path) -> Result<bool, EnablementError> {
    if !cfg!(windows) {
        return Ok(false);
    }
    Ok(configured_plan(root, service)?.is_some())
}

/// The service state and credential stores are never workspace authority.
pub(crate) fn private_paths(
    environment: &CatalogEnvironment,
) -> Result<PrivatePaths, SandboxConfigError> {
    PrivatePaths::resolve(environment.service_root(), &environment.home)
}

/// What file tools in `root` may not open unasked. It is read again for
/// every call, whether or not the sandbox is enabled, and an unreadable
/// environment is an error rather than an empty list.
pub(crate) fn workspace_private_paths(
    root: &Path,
    service: &Path,
) -> Result<PrivatePaths, EnablementError> {
    let environment = CatalogEnvironment::read(service).map_err(EnablementError::Catalog)?;
    Ok(private_paths(&environment)?.for_workspace(root))
}

/// Read the sandbox plan for `root` from resolved catalog sources.
pub(super) fn read_plan(
    root: &Path,
    sources: &CatalogSources,
) -> Result<Option<Plan>, SandboxConfigError> {
    let inputs = plan_inputs(sources);
    Plan::read(root, &inputs)
}

/// The plan the user's and the workspace's configuration select for
/// processes started in `root`; `None` when isolation is off.
pub(super) fn configured_plan(
    root: &Path,
    service: &Path,
) -> Result<Option<Plan>, EnablementError> {
    let environment = CatalogEnvironment::read(service).map_err(EnablementError::Catalog)?;
    let sources = CatalogSources::read(root, environment).map_err(EnablementError::Catalog)?;
    Ok(read_plan(root, &sources)?)
}

fn plan_inputs(sources: &CatalogSources) -> grapt_sandbox::plan::PlanInputs {
    let documents = sources
        .documents
        .iter()
        .map(|document| grapt_sandbox::plan::ConfigDocument {
            user_owned: user_owned(document.origin),
            sandbox: document
                .value
                .get("sandbox")
                .map(|value| config_value_to_json(value.value())),
        })
        .collect();
    grapt_sandbox::plan::PlanInputs {
        service_root: sources.environment.service_root().to_path_buf(),
        config_dir: sources.environment.config.clone(),
        home_dir: sources.environment.home.clone(),
        documents,
        document_paths: sources.document_paths.clone(),
        instruction_files: INSTRUCTION_FILES
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
    }
}

fn config_value_to_json(value: &ConfigValue) -> serde_json::Value {
    match value {
        ConfigValue::Null => serde_json::Value::Null,
        ConfigValue::Bool(flag) => serde_json::Value::Bool(*flag),
        // `sandbox` config has no numeric fields; unknown keys remain ignored while typed fields reject numbers.
        ConfigValue::Number(number) => serde_json::from_str::<serde_json::Number>(number.literal())
            .map(serde_json::Value::Number)
            .unwrap_or_else(|_| serde_json::Value::Number(0.into())),
        ConfigValue::String(text) => serde_json::Value::String(text.clone()),
        ConfigValue::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|item| config_value_to_json(item.value()))
                .collect(),
        ),
        ConfigValue::Object(entries) => serde_json::Value::Object(
            entries
                .iter()
                .map(|(key, val)| {
                    (
                        key.value().as_str().to_owned(),
                        config_value_to_json(val.value()),
                    )
                })
                .collect(),
        ),
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod posix {
    use std::path::PathBuf;

    use crate::process_control::SandboxSettleError;
    use crate::shell_environment::Environment;

    pub(in crate::tools) use grapt_sandbox::posix::{
        command_line, failed_cleanup, CommandLineError, Pending, PrepareError,
    };

    pub(in crate::tools) fn prepare(
        plan: &super::Plan,
        command_line: String,
        directory: PathBuf,
        environment: &Environment,
        write_targets: &[grapt_sandbox::WriteTarget],
        timeout_ms: u64,
    ) -> Result<Pending, PrepareError> {
        Pending::prepare(
            plan,
            command_line,
            directory,
            environment.iter(),
            write_targets,
            timeout_ms,
            || grapt_store::OsEntropy::draw_256().ok(),
        )
    }

    pub(in crate::tools) async fn settle(plan: &super::Plan) -> Result<(), SandboxSettleError> {
        grapt_sandbox::posix::settle(plan, grapt_tools::local::terminal::STOP_SETTLE_BOUND).await
    }

    pub(crate) fn helper_main(arguments: &[String]) -> Option<i32> {
        grapt_sandbox::posix::helper_main(arguments, || {
            grapt_store::OsRandomIds::seed()
                .map(|ids| ids.instance().to_owned())
                .map_err(grapt_sandbox::posix::ScratchEntropyError::new)
        })
    }
}

#[cfg(windows)]
pub(super) mod windows {
    use std::path::PathBuf;

    use crate::shell_environment::Environment;

    pub(in crate::tools) use grapt_sandbox::windows::{
        broker_directory, broker_environment, forwarded_command, helper_main, hold_interrupts,
        quote, Pending, QuoteError, WindowsSandboxError,
    };

    pub(in crate::tools) fn prepare(
        plan: &super::Plan,
        command_line: String,
        directory: PathBuf,
        environment: &Environment,
        write_targets: &[grapt_sandbox::WriteTarget],
        timeout_ms: u64,
    ) -> Result<Pending, WindowsSandboxError> {
        Pending::prepare(
            plan,
            command_line,
            directory,
            environment.iter(),
            write_targets,
            timeout_ms,
            || grapt_store::OsEntropy::draw_256().ok(),
        )
    }
}
