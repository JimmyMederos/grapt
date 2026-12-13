//! Read-only policy inspection before creating a service or Session.
use super::*;
use crate::catalog_config::CatalogEnvironment;

const SCHEMA: &str = "grapt.sandbox-policy.v1";
const CAPABILITIES: [&str; 1] = ["git_metadata_read_only/v1"];

/// Why the read-only policy report could not be produced.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PreflightError {
    #[error("sandbox policy requires absolute service and workspace paths")]
    RelativePaths,
    /// The catalog reader still reports text.
    #[error("{0}")]
    Catalog(String),
    #[error("{0}")]
    Config(#[from] SandboxConfigError),
    #[error("usage: sandbox-policy --capabilities | sandbox-policy --service <absolute-root> --directory <absolute-workspace>")]
    Usage,
    #[error("sandbox policy encoding failed: {0}")]
    Encode(#[source] serde_json::Error),
}

pub(crate) fn run(arguments: &[String]) -> Result<String, PreflightError> {
    let report = if arguments == ["--capabilities"] {
        serde_json::json!({"schema": SCHEMA, "capabilities": CAPABILITIES})
    } else if arguments.len() == 4 && arguments[0] == "--service" && arguments[2] == "--directory" {
        let service = Path::new(&arguments[1]);
        let directory = Path::new(&arguments[3]);
        if !service.is_absolute() || !directory.is_absolute() {
            return Err(PreflightError::RelativePaths);
        }
        let environment = CatalogEnvironment::read(service)
            .map_err(|error| PreflightError::Catalog(error.into()))?;
        let sources = CatalogSources::read(directory, environment)
            .map_err(|error| PreflightError::Catalog(error.into()))?;
        let plan = Plan::read(directory, &sources)?;
        let policy = plan.map(|plan| {
            serde_json::json!({
                "git_metadata_read_only": plan.git_metadata_read_only,
                "readable_roots": plan.readable,
                "writable_roots": plan.writable,
                "protected_paths": plan.protected,
                "denied_paths": plan.denied,
                "network": plan.network,
            })
        });
        serde_json::json!({
            "schema": SCHEMA, "capabilities": CAPABILITIES,
            "policy": policy, "realization": "not_started",
        })
    } else {
        return Err(PreflightError::Usage);
    };
    serde_json::to_string(&report).map_err(PreflightError::Encode)
}
