//! The one route from a typed identity to its raw value or wire spelling.

use crate::identity::{
    EventWireId, ExecutionWireId, MessageWireId, PermissionWireId, SessionWireId, Spelled,
    ToolCallWireId,
};
use grapt_api::wire::WireId;

/// Pass a Session identity from the wire to a domain-facing subscription.
pub fn session_identity(session: &SessionWireId) -> grapt_types::SessionId {
    session.as_inner().clone()
}

impl Spelled for SessionWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

impl Spelled for EventWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

impl Spelled for ExecutionWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

impl Spelled for ToolCallWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

impl Spelled for PermissionWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

impl Spelled for MessageWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

impl Spelled for WireId<grapt_types::OperationId> {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}
