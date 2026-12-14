//! User-owned configuration on disk: edits that keep comments, and bounded
//! publication serialized across service processes. MCP declarations, hook
//! imports and plugin installs all write through it.
pub(crate) mod edit;
pub(crate) mod file;
