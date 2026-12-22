//! Permission blocker domain. The blocker machine lives in `grapt-types`;
//! this crate owns the permission event vocabulary, strict decode, and the
//! lifecycle fold.

pub mod command_safety;
pub mod event;
pub mod fold;
mod policy {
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
}
pub mod prefix;
pub mod preset;
pub mod service;
pub mod session_mode;
mod tool_authority;

/// Narrow native filesystem amendments; remembered grants are literal paths
/// and never authorize the shell command that uses them.
pub const SANDBOX_WRITE_ACTION: &str = "sandbox.write";
/// Explicit per-executable permission to run an incompatible MSYS command
/// without OS containment. Ordinary command grants cannot authorize this.
pub const SANDBOX_MSYS_ACTION: &str = "sandbox.msys_unconfined";
/// A plugin integration method's declared argv, run outside the shell
/// sandbox. Ordinary command grants cannot authorize it.
pub const INTEGRATION_COMMAND_ACTION: &str = "plugin_integration_command";
/// Explicit consent for Windows shell command trees in this Session only.
pub const SANDBOX_MSYS_SESSION: &str = "windows-session-command-trees";

pub(crate) fn sandbox_amendment(action: &str) -> bool {
    matches!(action, SANDBOX_WRITE_ACTION | SANDBOX_MSYS_ACTION)
}

pub use event::{
    reply_as_str, CancelReason, PermissionAskedCoordinates, PermissionEvent, PermissionEventError,
};
// `PermissionReply` is owned by grapt-types; re-exported here only so existing
// callers keep one import path. There is no second definition.
pub use fold::{FoldOutcome, PermissionFold, RequestRecord};
pub use grapt_types::PermissionReply;
pub use service::{
    shorten, shown_consequences, CascadeSettled, DecisionIds, OrdinaryReply, PermissionConsequence,
    PermissionCreateEffect, PermissionError, PermissionHttpError, PermissionHttpLifecycle,
    PermissionHttpPage, PermissionHttpReply, PermissionHttpRequest, PermissionHttpSnapshot,
    PermissionHttpSource, PermissionHttpState, PermissionOwner, PermissionReplyCommand,
    PermissionReplyEffect, PermissionRequest, PermissionRevokeRuleCommand,
    PermissionRuleWithdrawal, PermissionService, ReplyOutcome, SavedPermissionRule,
    SessionPermissionRule, MAX_HTTP_SAVE_RESOURCE_BYTES,
};
pub use tool_authority::{
    CommittedPermissionCancellation, CommittedPermissionReply, PendingToolEffect,
    ToolAuthorizationError, ToolPermissionAuthority, MAX_PENDING_TOOL_PERMISSIONS,
};
