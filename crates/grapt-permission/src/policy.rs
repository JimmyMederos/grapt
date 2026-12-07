//! A session approval records the action named in a permission row. Resolved
//! capability coordinates and enforcement belong to the execution boundary.

/// The action a permission row names, before any capability resolution.
///
/// This is NOT authority. It cannot be compared against a
/// `grapt_types::CapabilityId` and cannot authorize an effect; it only lets
/// the interim service remember which action a Session reply covered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnresolvedAction(String);

impl UnresolvedAction {
    pub(crate) fn new(action: &str) -> Option<Self> {
        if action.is_empty() {
            return None;
        }
        Some(Self(action.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug)]
pub(crate) struct UnresolvedApproval {
    action: UnresolvedAction,
}

impl UnresolvedApproval {
    /// Private to this crate. Records an approval; grants nothing.
    pub(crate) fn record(action: UnresolvedAction) -> Self {
        Self { action }
    }

    /// The approved action. Deliberately returns the unresolved action and
    /// NOT a capability: there is no route from here to a governed effect.
    pub(crate) fn action(&self) -> &UnresolvedAction {
        &self.action
    }
}
