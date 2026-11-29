//! Validation shared by MCP registration and management commands.
use crate::command::arg_bound::check_len;
use crate::command_error::CommandError;

pub(super) fn server(value: Option<&String>) -> Result<String, CommandError> {
    let name = value
        .filter(|value| !value.starts_with('-'))
        .ok_or(CommandError::Mcp("MCP command requires a server name"))?;
    check_len("MCP server", name, 256)?;
    if matches!(name.as_str(), "." | "..") {
        return Err(CommandError::Mcp("MCP server name is not addressable"));
    }
    Ok(name.clone())
}
