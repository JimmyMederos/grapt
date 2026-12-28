//! Application selection and publication metadata for hosted MCP tools.
use super::{Declaration, LaunchIdentity, ServerEntry};
use crate::DiscoveredTool;
/// How many MCP tools one execution may publish, across ALL its servers, and
/// how many bytes of schema they may carry between them.
///
/// The per-server bounds in `McpBounds` cap what ONE server can inflate.
/// Neither caps the aggregate, and the aggregate is what reaches a prompt:
/// eight servers each just inside their own tool bound would publish a catalog
/// no single server was ever allowed to. These bounds are on the sum, and they
/// are deliberately smaller than the per-server product.
/// The instruction a bound StateEngine Session's resume tool carries, and
/// which the Session's own instructions repeat.
pub const BOUND_RESUME_GUIDANCE: &str =
    "Resume this Session's bound StateEngine continuity with stateengine_resume({}). Identity is supplied by the Session; omit agent_id and project_id even when the schema lists them.";

pub const MAX_PUBLISHED_TOOLS: usize = 256;
pub const MAX_PUBLISHED_SCHEMA_BYTES: usize = 512 * 1024;
pub(crate) use crate::host::publication::sanitize_name;
pub use crate::host::publication::WithheldTool;
use std::collections::BTreeMap;
pub type PublishedTools = crate::host::publication::PublishedTools<LaunchIdentity>;
pub type McpRoute = crate::host::publication::McpRoute<LaunchIdentity>;
pub type ConnectedCatalog<'a> = crate::host::publication::ConnectedCatalog<'a, LaunchIdentity>;

/// Project every connected server's catalog into the definitions a model is
/// shown, qualified by server.
///
/// Only CONNECTED servers contribute. A disabled or unusable server offers no
/// tools, and offering a model a tool that cannot be called would produce a
/// call this product must then refuse — a failure invented by the prompt
/// rather than reported by it.
#[cfg(test)]
pub(crate) fn tool_definitions(
    entries: &BTreeMap<String, ServerEntry>,
    builtins: &[&str],
) -> PublishedTools {
    tool_definitions_for_session_with_reserved(entries, builtins, &[], false, None)
}

pub fn tool_definitions_for_session_with_reserved(
    entries: &BTreeMap<String, ServerEntry>,
    builtins: &[&str],
    reserved: &[&str],
    bound_resume: bool,
    bundled_stateengine: Option<&Declaration>,
) -> PublishedTools {
    let connected: Vec<ConnectedCatalog<'_>> = entries
        .iter()
        .filter_map(|(server, entry)| match entry {
            // A connection a caller has OBSERVED dead publishes nothing. Its
            // catalog describes a pipe that is gone.
            ServerEntry::Live(live)
                if live.observed_unusable().is_some() || live.tools_pending() =>
            {
                None
            }
            ServerEntry::Live(live) => Some(ConnectedCatalog {
                server: server.as_str(),
                launch: live.launch().clone(),
                catalog: live.catalog(),
            }),
            ServerEntry::Disabled | ServerEntry::Unusable(..) => None,
        })
        .collect();
    let mut published = tool_definitions_from_bound_with_reserved(
        &connected,
        builtins,
        reserved,
        bound_resume,
        bundled_stateengine,
    );
    for (server, entry) in entries {
        if let ServerEntry::Live(live) = entry {
            if live.observed_unusable().is_none() && !live.tools_pending() {
                if let Some(text) = live
                    .identity()
                    .instructions()
                    .filter(|text| !text.trim().is_empty())
                {
                    published
                        .instructions
                        .insert(server.clone(), text.to_owned());
                }
            }
        }
    }
    published
}

#[cfg(test)]
pub(crate) fn tool_definitions_from(
    connected: &[ConnectedCatalog<'_>],
    builtins: &[&str],
) -> PublishedTools {
    tool_definitions_from_bound_with_reserved(connected, builtins, &[], false, None)
}

pub fn tool_definitions_from_bound_with_reserved(
    connected: &[ConnectedCatalog<'_>],
    builtins: &[&str],
    reserved: &[&str],
    bound_resume: bool,
    bundled_stateengine: Option<&Declaration>,
) -> PublishedTools {
    // Product-internal host effects keep their names from every server, even
    // when a caller names no built-ins: the dispatcher answers them first.
    let all_reserved = builtins.iter().chain(reserved).copied().collect::<Vec<_>>();
    // Runtime registrations may have replaced the configured server. Only
    // the actual connection to the implicit declaration gets its Atlas name.
    let bundled_atlas = connected.iter().any(|entry| {
        entry.server == "stateengine"
            && Some(entry.launch.declaration.as_ref()) == bundled_stateengine
    });
    crate::host::publication::tool_definitions_from(
        connected,
        &all_reserved,
        &SessionPolicy {
            bound_resume,
            bundled_atlas,
        },
    )
}

struct SessionPolicy {
    bundled_atlas: bool,
    bound_resume: bool,
}

impl crate::host::publication::PublicationPolicy for SessionPolicy {
    fn name(&self, server: &str, tool: &crate::McpToolName) -> String {
        if self.bundled_atlas && server == "stateengine" && tool.as_str() == "stateengine_atlas" {
            return tool.as_str().to_owned();
        }
        crate::host::publication::qualified_tool_name(server, tool.as_str())
    }

    fn max_tools(&self) -> usize {
        MAX_PUBLISHED_TOOLS
    }

    fn max_schema_bytes(&self) -> usize {
        MAX_PUBLISHED_SCHEMA_BYTES
    }

    fn max_description_bytes(&self) -> usize {
        grapt_provider::tool_eligibility::MAX_TOOL_DESCRIPTION_BYTES
    }

    fn description(&self, server: &str, tool: &DiscoveredTool) -> Option<String> {
        if self.bound_resume
            && server == "stateengine"
            && tool.name().as_str() == "stateengine_resume"
        {
            Some(BOUND_RESUME_GUIDANCE.to_owned())
        } else {
            tool.description().map(str::to_owned)
        }
    }
}
