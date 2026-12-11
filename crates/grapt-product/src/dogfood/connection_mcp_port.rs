//! Crate-internal bridge exposing dogfood-scoped MCP helpers to extracted top-level modules.
use std::time::Duration;

use grapt_mcp::{McpToolName, ToolCallOutcome};
use serde_json::Value;

use super::catalog_config::CatalogSources;
use super::mcp::{LaunchIdentity, McpCallRefusal, McpRegistry};

pub(crate) struct ContinuityMcpCall<'a> {
    pub(crate) location: &'a str,
    pub(crate) server: &'a str,
    pub(crate) tool: &'a McpToolName,
    pub(crate) approved: &'a LaunchIdentity,
    pub(crate) call_id: &'a str,
    pub(crate) arguments: Value,
    pub(crate) deadline: Duration,
    pub(crate) metadata: Option<Value>,
}

pub(crate) fn read_roots(
    sources: &CatalogSources,
    workspace: &str,
) -> Result<super::mcp::roots::Config, super::mcp::roots::RootConfigurationError> {
    super::mcp::roots::Config::read(sources, workspace)
}

pub(crate) async fn call_continuity(
    registry: &McpRegistry,
    call: ContinuityMcpCall<'_>,
) -> Result<ToolCallOutcome, McpCallRefusal> {
    registry
        .call_with(
            call.location,
            call.server,
            call.tool,
            call.approved,
            call.call_id,
            call.arguments,
            call.deadline,
            None,
            None,
            call.metadata,
        )
        .await
}
