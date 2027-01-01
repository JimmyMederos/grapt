//! The native client's closed HTTP operation vocabulary.

mod domains;
mod path;
mod session;

pub use domains::{
    CatalogOperation, FormOperation, IntegrationOperation, McpOperation, PermissionOperation,
};
pub use session::SessionOperation;

/// A route this client drives, named by its frozen `operationId` and grouped
/// by domain.
///
/// The client never types a path literal at a call site. It names an
/// operation and this table resolves the path, so a path that drifts from the
/// frozen record drifts in exactly one place and one test catches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Operation {
    /// `v2.health.get`
    HealthGet,
    /// Integrations, OAuth flows, auth status, and credentials.
    Integration(IntegrationOperation),
    /// Location-scoped catalogs, workspace views, plugins, hooks, and usage.
    Catalog(CatalogOperation),
    /// Global and session-scoped forms.
    Form(FormOperation),
    /// Session lifecycle, turns, history, undo/rewind, and session configuration.
    Session(SessionOperation),
    /// `v2.event.subscribe` — volatile SSE, no replay cursor.
    EventSubscribe,
    /// Permission asks, replies, and sandbox grants.
    Permission(PermissionOperation),
    /// MCP server discovery, inspection, authentication, and configuration.
    Mcp(McpOperation),
}

/// The HTTP method a frozen operation is reached by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }
}

impl Operation {
    /// Every operation this client is allowed to reach, in journey order.
    ///
    /// The route-closure witness derives its expectation from this route table. An
    /// operation absent from here is one the client may not drive, and an
    /// operation here that the frozen record does not declare fails the
    /// closure test.
    pub const ALL: &'static [Operation] = &[
        Operation::HealthGet,
        Operation::Integration(IntegrationOperation::List),
        Operation::Integration(IntegrationOperation::KeyConnect),
        Operation::Integration(IntegrationOperation::OAuthConnect),
        Operation::Integration(IntegrationOperation::OAuthStatus),
        Operation::Integration(IntegrationOperation::OAuthCancel),
        Operation::Integration(IntegrationOperation::OAuthComplete),
        Operation::Integration(IntegrationOperation::CredentialRename),
        Operation::Integration(IntegrationOperation::CredentialRemove),
        Operation::Catalog(CatalogOperation::ProviderList),
        Operation::Catalog(CatalogOperation::ProjectList),
        Operation::Catalog(CatalogOperation::ProjectCurrent),
        Operation::Catalog(CatalogOperation::AgentList),
        Operation::Catalog(CatalogOperation::ModelList),
        Operation::Catalog(CatalogOperation::ModelDefault),
        Operation::Catalog(CatalogOperation::CommandList),
        Operation::Catalog(CatalogOperation::CommandInspect),
        Operation::Session(SessionOperation::InstructionInspect),
        Operation::Session(SessionOperation::Context),
        Operation::Session(SessionOperation::List),
        Operation::Session(SessionOperation::Create),
        Operation::Session(SessionOperation::Fork),
        Operation::Session(SessionOperation::SideQuestion),
        Operation::Session(SessionOperation::Get),
        Operation::Session(SessionOperation::AgentSelect),
        Operation::Session(SessionOperation::ModelSelect),
        Operation::Form(FormOperation::RequestList),
        Operation::Form(FormOperation::GlobalGet),
        Operation::Form(FormOperation::GlobalState),
        Operation::Form(FormOperation::GlobalReply),
        Operation::Form(FormOperation::GlobalCancel),
        Operation::Form(FormOperation::SessionList),
        Operation::Form(FormOperation::SessionGet),
        Operation::Form(FormOperation::SessionState),
        Operation::Form(FormOperation::SessionReply),
        Operation::Form(FormOperation::SessionCancel),
        Operation::Session(SessionOperation::Prompt),
        Operation::Session(SessionOperation::PendingList),
        Operation::Session(SessionOperation::Interrupt),
        Operation::Session(SessionOperation::Compact),
        Operation::Session(SessionOperation::RewindPreview),
        Operation::Session(SessionOperation::Rewind),
        Operation::Session(SessionOperation::UndoPreview),
        Operation::Session(SessionOperation::Undo),
        Operation::Session(SessionOperation::RedoPreview),
        Operation::Session(SessionOperation::Redo),
        Operation::Session(SessionOperation::Shell),
        Operation::Session(SessionOperation::SandboxWorktreeConfigGet),
        Operation::Session(SessionOperation::SandboxWorktreeConfigCreate),
        Operation::Session(SessionOperation::Reconcile),
        Operation::Session(SessionOperation::Rename),
        Operation::Session(SessionOperation::Delete),
        Operation::Session(SessionOperation::MessageList),
        Operation::Session(SessionOperation::Snapshot),
        Operation::EventSubscribe,
        Operation::Permission(PermissionOperation::RequestList),
        Operation::Permission(PermissionOperation::SandboxGrantList),
        Operation::Permission(PermissionOperation::SandboxGrantRevoke),
        Operation::Session(SessionOperation::SubagentModelGet),
        Operation::Permission(PermissionOperation::SessionList),
        Operation::Permission(PermissionOperation::SessionCreate),
        Operation::Permission(PermissionOperation::SessionGet),
        Operation::Permission(PermissionOperation::SessionReply),
        Operation::Mcp(McpOperation::List),
        Operation::Catalog(CatalogOperation::WorkspaceDiff),
        Operation::Catalog(CatalogOperation::UsageDays),
        Operation::Catalog(CatalogOperation::WorkspaceWorktree),
        Operation::Catalog(CatalogOperation::ClaudePlugin),
        Operation::Mcp(McpOperation::Inspect),
        Operation::Mcp(McpOperation::Auth),
        Operation::Mcp(McpOperation::Content),
        Operation::Mcp(McpOperation::Configuration),
        Operation::Mcp(McpOperation::Reconnect),
        Operation::Mcp(McpOperation::Approval),
        Operation::Session(SessionOperation::PresetGet),
        Operation::Session(SessionOperation::PresetSelect),
        Operation::Session(SessionOperation::Active),
        Operation::Session(SessionOperation::MessageGet),
        Operation::Catalog(CatalogOperation::SkillList),
        Operation::Mcp(McpOperation::Add),
        Operation::Mcp(McpOperation::Replace),
        Operation::Mcp(McpOperation::ConfigurationList),
        Operation::Catalog(CatalogOperation::HookImport),
        Operation::Session(SessionOperation::CapabilityPut),
        Operation::Session(SessionOperation::InstructionEntryPut),
        Operation::Integration(IntegrationOperation::AuthStatus),
        Operation::Integration(IntegrationOperation::EnvConnect),
        Operation::Integration(IntegrationOperation::OAuthChallenge),
    ];

    /// The frozen `operationId`.
    pub fn operation_id(self) -> &'static str {
        match self {
            Operation::HealthGet => "v2.health.get",
            Operation::EventSubscribe => "v2.event.subscribe",
            Operation::Integration(op) => op.operation_id(),
            Operation::Catalog(op) => op.operation_id(),
            Operation::Form(op) => op.operation_id(),
            Operation::Session(op) => op.operation_id(),
            Operation::Permission(op) => op.operation_id(),
            Operation::Mcp(op) => op.operation_id(),
        }
    }

    /// The frozen templated path.
    pub fn template(self) -> &'static str {
        match self {
            Operation::HealthGet => "/api/health",
            Operation::EventSubscribe => "/api/event",
            Operation::Integration(op) => op.template(),
            Operation::Catalog(op) => op.template(),
            Operation::Form(op) => op.template(),
            Operation::Session(op) => op.template(),
            Operation::Permission(op) => op.template(),
            Operation::Mcp(op) => op.template(),
        }
    }

    pub fn method(self) -> Method {
        match self {
            Operation::HealthGet | Operation::EventSubscribe => Method::Get,
            Operation::Integration(op) => op.method(),
            Operation::Catalog(op) => op.method(),
            Operation::Form(op) => op.method(),
            Operation::Session(op) => op.method(),
            Operation::Permission(op) => op.method(),
            Operation::Mcp(op) => op.method(),
        }
    }
}
