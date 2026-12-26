//! Leaf identifiers and lightweight state projections shared across TUI layers.

use grapt_client::{wire::SessionWireId, SessionSummary, SharedSlice};

#[derive(Debug)]
pub struct Preview {
    pub session: SessionWireId,
    pub rows: Vec<SharedSlice>,
}

/// The identity a command carries from the UI's send to its result. Minted
/// once, by `Handoff::envelope`, and travelling with the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct CommandId(pub(crate) u64);

#[cfg(test)]
impl CommandId {
    /// A fixed identity for tests that drive one owner directly.
    pub(crate) const TEST: Self = Self(0);
}

/// The connection as the footer names it, from the client's own state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Link {
    #[default]
    Connected,
    Reconnecting(Option<u32>),
    Offline,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    pub used: Option<u64>,
    pub capacity: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub display_name: Option<String>,
    pub context: Context,
    pub row: SessionSummary,
    pub status: String,
    pub current: bool,
}
