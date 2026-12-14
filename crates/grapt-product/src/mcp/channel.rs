//! The MCP channel vocabulary the product holds its connections through.
pub(crate) use grapt_mcp::host::channel::{
    ChannelError, McpChannel, ProgressObserver, ServerRequestHandler,
};
pub(crate) use grapt_mcp::host::connection::ConnectionSlot;

#[cfg(test)]
#[path = "channel_write_tests.rs"]
mod write_tests;
