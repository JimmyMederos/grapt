//! Compatibility surface and extension-level tool publication for MCP.
//!
//! All MCP protocol, transport, OAuth, registry, elicitation, roots, stderr,
//! and subscription runtime ownership lives in `grapt-mcp::runtime`. This
//! module re-exports that surface and binds `grapt-extensions`'s reserved
//! host tool names (`crate::tool_names::RESERVED_TOOL_NAMES`) when projecting
//! connected catalogs into model-facing tool definitions.

use std::collections::BTreeMap;

pub use grapt_mcp::runtime::auth;
pub use grapt_mcp::runtime::catalog_events;
pub use grapt_mcp::runtime::content;
pub use grapt_mcp::runtime::elicitation;
pub use grapt_mcp::runtime::nested_startup;
/// Workspace roots runtime surface plus extension-catalog `mcpRoots` parsing.
pub mod roots {
    pub use grapt_mcp::runtime::roots::*;

    use crate::{user_owned, CatalogDocument, CatalogSources};

    pub fn read_config(
        sources: &CatalogSources,
        workspace: &str,
    ) -> Result<Config, RootConfigurationError> {
        let mut additional = Vec::new();
        for document in &sources.documents {
            let Some(roots) = document.value.get("mcpRoots") else {
                continue;
            };
            let roots = roots
                .value()
                .as_array()
                .filter(|roots| roots.len() <= 32)
                .ok_or_else(|| document_error(document, RootPathError::ArrayBounds))?;
            let paths = roots
                .iter()
                .map(|root| {
                    root.value()
                        .as_str()
                        .ok_or(RootPathError::NonPathEntry)
                        .and_then(validate_path)
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|reason| document_error(document, reason))?;
            // A repository can configure a server, but cannot disclose other
            // folders through a declaration that a model or checkout controls.
            if user_owned(document.origin) {
                additional = paths;
            }
        }
        Config::from_paths(workspace, additional)
    }

    fn document_error(document: &CatalogDocument, source: RootPathError) -> RootConfigurationError {
        RootConfigurationError::document(document.refusal(&source.to_string()), source)
    }
}
pub use grapt_mcp::runtime::sink;
pub use grapt_mcp::runtime::stderr_tail;

#[cfg(feature = "testkit")]
pub use grapt_mcp::runtime::registry;
#[cfg(feature = "testkit")]
pub use grapt_mcp::runtime::MAX_PUBLISHED_SCHEMA_BYTES;

pub use grapt_mcp::runtime::describe_launch;
pub use grapt_mcp::runtime::folder_key;
pub use grapt_mcp::runtime::registry_with_forms;
pub use grapt_mcp::runtime::session_key;
pub use grapt_mcp::runtime::CallTarget;
pub use grapt_mcp::runtime::Declaration;
pub use grapt_mcp::runtime::LaunchIdentity;
pub use grapt_mcp::runtime::LiveServer;
pub use grapt_mcp::runtime::McpCallRefusal;
pub use grapt_mcp::runtime::McpRegistry;
pub use grapt_mcp::runtime::McpRoute;
pub use grapt_mcp::runtime::McpTimeouts;
pub use grapt_mcp::runtime::PublishedTools;
pub use grapt_mcp::runtime::RegistryEditError;
pub use grapt_mcp::runtime::RegistryInitError;
pub use grapt_mcp::runtime::RuntimeChange;
pub use grapt_mcp::runtime::RuntimeEdit;
pub use grapt_mcp::runtime::ServerEntry;
pub use grapt_mcp::runtime::ToolCall;
pub use grapt_mcp::runtime::TurnHold;
pub use grapt_mcp::runtime::WithheldTool;
pub use grapt_mcp::runtime::BOUND_RESUME_GUIDANCE;

/// Project every connected server's catalog into model-facing tool definitions,
/// withholding names that collide with `builtins` or product-internal reserved
/// tool actions.
pub fn tool_definitions(
    entries: &BTreeMap<String, ServerEntry>,
    builtins: &[&str],
) -> PublishedTools {
    tool_definitions_for_session(entries, builtins, false, None)
}

/// Project every connected server's catalog for a session, applying
/// `crate::tool_names::RESERVED_TOOL_NAMES` and optional bound-resume guidance.
pub fn tool_definitions_for_session(
    entries: &BTreeMap<String, ServerEntry>,
    builtins: &[&str],
    bound_resume: bool,
    bundled_stateengine: Option<&Declaration>,
) -> PublishedTools {
    grapt_mcp::runtime::tool_definitions_for_session_with_reserved(
        entries,
        builtins,
        crate::tool_names::RESERVED_TOOL_NAMES,
        bound_resume,
        bundled_stateengine,
    )
}

#[cfg(test)]
pub(crate) fn tool_definitions_from(
    connected: &[grapt_mcp::runtime::ConnectedCatalog<'_>],
    builtins: &[&str],
) -> PublishedTools {
    tool_definitions_from_bound(connected, builtins, false)
}

#[cfg(test)]
pub(crate) fn tool_definitions_from_bound(
    connected: &[grapt_mcp::runtime::ConnectedCatalog<'_>],
    builtins: &[&str],
    bound_resume: bool,
) -> PublishedTools {
    grapt_mcp::runtime::tool_definitions_from_bound_with_reserved(
        connected,
        builtins,
        crate::tool_names::RESERVED_TOOL_NAMES,
        bound_resume,
        None,
    )
}

#[cfg(test)]
mod continuity_startup_tests;
#[cfg(test)]
mod publication_tests;
