//! Session lifecycle, turns, history, undo/rewind, and configuration operations.

use super::Method;

/// Session-scoped HTTP operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SessionOperation {
    /// Native read-only last-captured instruction inspection.
    InstructionInspect,
    /// Native read-only sizes of what fills the session's context.
    Context,
    /// `v2.session.switchAgent` — bind one session to an agent.
    AgentSelect,
    /// `v2.session.switchModel` — bind one session to a model.
    ModelSelect,
    /// `v2.session.list` — the session picker's source.
    List,
    /// `v2.session.create`
    Create,
    /// Fork a selected conversation prefix.
    Fork,
    SideQuestion,
    /// `v2.session.get` — selecting one session.
    Get,
    /// `v2.session.prompt` — prompt submission.
    Prompt,
    /// `v2.session.pending.list` — admitted inputs awaiting promotion.
    PendingList,
    /// `v2.session.interrupt` — the cancellation affordance.
    Interrupt,
    /// `v2.session.compact` — the composer's `/compact` command.
    Compact,
    /// Native conversation cutoff preview and commit.
    RewindPreview,
    Rewind,
    UndoPreview,
    Undo,
    /// Re-applying the most recent file undo: preview, then commit.
    RedoPreview,
    Redo,
    /// `v2.session.shell` — the composer's `!command` shell run.
    Shell,
    /// Native read-only compatibility preview and explicit user-consent creation.
    SandboxWorktreeConfigGet,
    SandboxWorktreeConfigCreate,
    /// Native: record nested tool runs lost with their process as unknown.
    Reconcile,
    /// `v2.session.rename` — the composer's `/rename` command.
    Rename,
    /// Delete through the existing authenticated session lifecycle contract.
    Delete,
    /// `v2.message.list` — the durable re-list that reconciles a stream gap.
    MessageList,
    /// One coherent snapshot at a committed position: rows, permissions,
    /// forms, execution and open live text. Not in the frozen record; an
    /// older service answers 404, which the client refuses as too old.
    Snapshot,
    /// Which model this session's SUBAGENTS run as.
    ///
    /// Read-only here. The client presents the selection; changing it is a
    /// separate operation this client does not perform.
    SubagentModelGet,
    /// Approved resolved selected/effective read (PRESET-AT-LAUNCH).
    PresetGet,
    PresetSelect,
    /// `v2.session.active` — the Sessions with a run in progress.
    Active,
    /// `v2.session.message` — one durable message, by its own identity.
    MessageGet,
    /// `v2.session.stateengine.capability.put` — a seat's capability.
    CapabilityPut,
    /// `v2.session.instructions.entry.put` — one keyed instruction entry.
    InstructionEntryPut,
}

impl SessionOperation {
    /// The frozen or approved-extension `operationId`.
    pub fn operation_id(self) -> &'static str {
        match self {
            Self::InstructionInspect => "grapt.instructions.inspect",
            Self::Context => "grapt.session.context",
            Self::AgentSelect => "v2.session.switchAgent",
            Self::ModelSelect => "v2.session.switchModel",
            Self::List => "v2.session.list",
            Self::Create => "v2.session.create",
            Self::Fork => "v2.session.fork",
            Self::SideQuestion => "v2.session.side",
            Self::Get => "v2.session.get",
            Self::Prompt => "v2.session.prompt",
            Self::PendingList => "v2.session.pending.list",
            Self::Interrupt => "v2.session.interrupt",
            Self::Compact => "v2.session.compact",
            Self::RewindPreview => "grapt.session.rewind.preview",
            Self::Rewind => "grapt.session.rewind",
            Self::UndoPreview => "grapt.session.undo.preview",
            Self::Undo => "grapt.session.undo",
            Self::RedoPreview => "grapt.session.redo.preview",
            Self::Redo => "grapt.session.redo",
            Self::Shell => "v2.session.shell",
            Self::SandboxWorktreeConfigGet => "grapt.session.sandbox.worktreeConfig.get",
            Self::SandboxWorktreeConfigCreate => "grapt.session.sandbox.worktreeConfig.create",
            Self::Reconcile => "grapt.session.reconcile",
            Self::Rename => "v2.session.rename",
            Self::Delete => "v2.session.remove",
            Self::MessageList => "v2.message.list",
            Self::Snapshot => "grapt.session.snapshot",
            Self::SubagentModelGet => "v2.session.subagentModel.get",
            Self::PresetGet => "v2.session.preset.get",
            Self::PresetSelect => "v2.session.preset",
            Self::Active => "v2.session.active",
            Self::MessageGet => "v2.session.message",
            Self::CapabilityPut => "v2.session.stateengine.capability.put",
            Self::InstructionEntryPut => "v2.session.instructions.entry.put",
        }
    }

    /// The frozen or approved-extension templated path.
    pub fn template(self) -> &'static str {
        match self {
            Self::InstructionInspect => "/api/session/{sessionID}/instructions/inspect",
            Self::Context => "/api/session/{sessionID}/context",
            Self::AgentSelect => "/api/session/{sessionID}/agent",
            Self::ModelSelect => "/api/session/{sessionID}/model",
            Self::List | Self::Create => "/api/session",
            Self::Get | Self::Delete => "/api/session/{sessionID}",
            Self::Prompt => "/api/session/{sessionID}/prompt",
            Self::PendingList => "/api/session/{sessionID}/pending",
            Self::Interrupt => "/api/session/{sessionID}/interrupt",
            Self::Compact => "/api/session/{sessionID}/compact",
            Self::Fork => "/api/session/{sessionID}/fork",
            Self::SideQuestion => "/api/session/{sessionID}/side",
            Self::RewindPreview => "/api/session/{sessionID}/rewind/preview",
            Self::Rewind => "/api/session/{sessionID}/rewind",
            Self::UndoPreview => "/api/session/{sessionID}/undo/preview",
            Self::Undo => "/api/session/{sessionID}/undo",
            Self::RedoPreview => "/api/session/{sessionID}/redo/preview",
            Self::Redo => "/api/session/{sessionID}/redo",
            Self::Shell => "/api/session/{sessionID}/shell",
            Self::SandboxWorktreeConfigGet | Self::SandboxWorktreeConfigCreate => {
                "/api/session/{sessionID}/sandbox/worktree-config"
            }
            Self::Reconcile => "/api/session/{sessionID}/reconcile",
            Self::Rename => "/api/session/{sessionID}/rename",
            Self::MessageList => "/api/session/{sessionID}/message",
            Self::Snapshot => "/api/session/{sessionID}/snapshot",
            Self::SubagentModelGet => "/api/session/{sessionID}/subagent-model",
            Self::PresetGet | Self::PresetSelect => "/api/session/{sessionID}/preset",
            Self::Active => "/api/session/active",
            Self::MessageGet => "/api/session/{sessionID}/message/{messageID}",
            Self::CapabilityPut => "/api/session/{sessionID}/stateengine/capability",
            Self::InstructionEntryPut => "/api/session/{sessionID}/instructions/entries/{key}",
        }
    }

    pub fn method(self) -> Method {
        match self {
            Self::InstructionInspect
            | Self::Context
            | Self::SubagentModelGet
            | Self::List
            | Self::Get
            | Self::SandboxWorktreeConfigGet
            | Self::PendingList
            | Self::MessageList
            | Self::Snapshot
            | Self::PresetGet
            | Self::Active
            | Self::MessageGet => Method::Get,
            Self::Create
            | Self::Fork
            | Self::SideQuestion
            | Self::AgentSelect
            | Self::ModelSelect
            | Self::Prompt
            | Self::Interrupt
            | Self::Rename
            | Self::Compact
            | Self::RewindPreview
            | Self::Rewind
            | Self::UndoPreview
            | Self::Undo
            | Self::RedoPreview
            | Self::Redo
            | Self::Shell
            | Self::SandboxWorktreeConfigCreate
            | Self::Reconcile
            | Self::PresetSelect => Method::Post,
            Self::CapabilityPut | Self::InstructionEntryPut => Method::Put,
            Self::Delete => Method::Delete,
        }
    }
}
