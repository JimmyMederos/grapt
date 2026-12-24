//! Domain-grouped sub-enums for non-session HTTP operations.

use super::Method;

/// Integration, OAuth, auth-status, and credential operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IntegrationOperation {
    List,
    KeyConnect,
    OAuthConnect,
    OAuthStatus,
    OAuthCancel,
    OAuthComplete,
    CredentialRename,
    CredentialRemove,
    /// Native loopback-only status of every connection's sign-in.
    AuthStatus,
    /// Native connection from credentials the service's environment holds.
    EnvConnect,
    /// Native sign-in challenge of one OAuth attempt.
    OAuthChallenge,
}

impl IntegrationOperation {
    /// The frozen or approved-extension `operationId`.
    pub fn operation_id(self) -> &'static str {
        match self {
            Self::List => "v2.integration.list",
            Self::KeyConnect => "v2.integration.connect.key",
            Self::OAuthConnect => "v2.integration.oauth.connect",
            Self::OAuthStatus => "v2.integration.oauth.status",
            Self::OAuthCancel => "v2.integration.oauth.cancel",
            Self::OAuthComplete => "v2.integration.oauth.complete",
            Self::CredentialRename => "v2.credential.update",
            Self::CredentialRemove => "v2.credential.remove",
            Self::AuthStatus => "grapt.auth.status",
            Self::EnvConnect => "grapt.integration.connect.env",
            Self::OAuthChallenge => "grapt.integration.oauth.challenge",
        }
    }

    /// The frozen or approved-extension templated path.
    pub fn template(self) -> &'static str {
        match self {
            Self::List => "/api/integration",
            Self::KeyConnect => "/api/integration/{integrationID}/connect/key",
            Self::OAuthConnect => "/api/integration/{integrationID}/connect/oauth",
            Self::OAuthStatus | Self::OAuthCancel => {
                "/api/integration/{integrationID}/connect/oauth/{attemptID}"
            }
            Self::OAuthComplete => {
                "/api/integration/{integrationID}/connect/oauth/{attemptID}/complete"
            }
            Self::CredentialRename | Self::CredentialRemove => "/api/credential/{credentialID}",
            Self::AuthStatus => "/api/auth/status",
            Self::EnvConnect => "/api/integration/{integrationID}/connect/env",
            Self::OAuthChallenge => {
                "/api/integration/{integrationID}/connect/oauth/{attemptID}/challenge"
            }
        }
    }

    pub fn method(self) -> Method {
        match self {
            Self::List | Self::OAuthStatus | Self::AuthStatus | Self::OAuthChallenge => Method::Get,
            Self::KeyConnect | Self::OAuthConnect | Self::OAuthComplete | Self::EnvConnect => {
                Method::Post
            }
            Self::CredentialRename => Method::Patch,
            Self::CredentialRemove | Self::OAuthCancel => Method::Delete,
        }
    }
}

/// Location-scoped catalog, workspace, plugin, hook, and usage operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CatalogOperation {
    /// `v2.provider.list` — the catalog a session is created against.
    ProviderList,
    /// `v2.project.list` — the project gateway's source.
    ProjectList,
    /// `v2.project.current` — which project a directory resolves to.
    ProjectCurrent,
    /// `v2.agent.list` — the agent roster for a project location.
    AgentList,
    /// `v2.model.list` — the model picker's source for a project location.
    ModelList,
    /// `v2.model.default` — the model a location starts on.
    ModelDefault,
    /// `v2.command.list` — location-scoped prompt templates.
    CommandList,
    /// Native provenance and trust inspection.
    CommandInspect,
    /// Native read-only backend workspace diff.
    WorkspaceDiff,
    /// Native read-only usage this device recorded, by UTC day and model.
    UsageDays,
    /// Native authenticated Git checkout management.
    WorkspaceWorktree,
    ClaudePlugin,
    /// `v2.skill.list` — the skills a location offers.
    SkillList,
    /// Native import of hooks into the location's configuration.
    HookImport,
}

impl CatalogOperation {
    /// The frozen or approved-extension `operationId`.
    pub fn operation_id(self) -> &'static str {
        match self {
            Self::ProviderList => "v2.provider.list",
            Self::ProjectList => "v2.project.list",
            Self::ProjectCurrent => "v2.project.current",
            Self::AgentList => "v2.agent.list",
            Self::ModelList => "v2.model.list",
            Self::ModelDefault => "v2.model.default",
            Self::CommandList => "v2.command.list",
            Self::CommandInspect => "grapt.command.inspect",
            Self::WorkspaceDiff => "grapt.workspace.diff",
            Self::UsageDays => "grapt.usage.days",
            Self::WorkspaceWorktree => "grapt.workspace.worktree",
            Self::ClaudePlugin => "grapt.plugin.claude",
            Self::SkillList => "v2.skill.list",
            Self::HookImport => "grapt.config.hooks.import",
        }
    }

    /// The frozen or approved-extension templated path.
    pub fn template(self) -> &'static str {
        match self {
            Self::ProviderList => "/api/provider",
            Self::ProjectList => "/api/project",
            Self::ProjectCurrent => "/api/project/current",
            Self::AgentList => "/api/agent",
            Self::ModelList => "/api/model",
            Self::ModelDefault => "/api/model/default",
            Self::CommandList => "/api/command",
            Self::CommandInspect => "/api/command/inspect",
            Self::WorkspaceDiff => "/api/workspace/diff",
            Self::UsageDays => "/api/usage/days",
            Self::WorkspaceWorktree => "/api/workspace/worktree",
            Self::ClaudePlugin => "/api/plugin/claude",
            Self::SkillList => "/api/skill",
            Self::HookImport => "/api/config/import-hooks",
        }
    }

    pub fn method(self) -> Method {
        match self {
            Self::ProviderList
            | Self::ProjectList
            | Self::ProjectCurrent
            | Self::AgentList
            | Self::ModelList
            | Self::ModelDefault
            | Self::CommandList
            | Self::CommandInspect
            | Self::WorkspaceDiff
            | Self::UsageDays
            | Self::SkillList => Method::Get,
            Self::WorkspaceWorktree | Self::ClaudePlugin | Self::HookImport => Method::Post,
        }
    }
}

/// Global and session-scoped form elicitation operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FormOperation {
    /// `v2.form.request.list` — pending forms across sessions.
    RequestList,
    /// Approved native authenticated location-scoped elicitation routes.
    GlobalGet,
    GlobalState,
    GlobalReply,
    GlobalCancel,
    /// `v2.session.form.list` — pending forms in one session.
    SessionList,
    /// `v2.session.form.get` — one form, by its own identity.
    SessionGet,
    /// `v2.session.form.state` — a form's settlement state, separately from
    /// its content.
    ///
    /// This is the route that answers "is this still open?" without re-reading
    /// the form body, and it is the one that keeps a SUSPENDED form legible: a
    /// form the client can no longer see in a list is not thereby cancelled.
    SessionState,
    /// `v2.session.form.reply` — settle a form by answering it.
    SessionReply,
    /// `v2.session.form.cancel` — settle a form by declining it.
    ///
    /// Cancelling is the client's ONLY other settlement. "Not answered" is not
    /// a third one: an unanswered form stays open, and a suspended form is
    /// still replyable later.
    SessionCancel,
}

impl FormOperation {
    /// The frozen or approved-extension `operationId`.
    pub fn operation_id(self) -> &'static str {
        match self {
            Self::RequestList => "v2.form.request.list",
            Self::GlobalGet => "grapt.form.get",
            Self::GlobalState => "grapt.form.state",
            Self::GlobalReply => "grapt.form.reply",
            Self::GlobalCancel => "grapt.form.cancel",
            Self::SessionList => "v2.session.form.list",
            Self::SessionGet => "v2.session.form.get",
            Self::SessionState => "v2.session.form.state",
            Self::SessionReply => "v2.session.form.reply",
            Self::SessionCancel => "v2.session.form.cancel",
        }
    }

    /// The frozen or approved-extension templated path.
    pub fn template(self) -> &'static str {
        match self {
            Self::RequestList => "/api/form/request",
            Self::GlobalGet => "/api/session/global/form/{formID}",
            Self::GlobalState => "/api/session/global/form/{formID}/state",
            Self::GlobalReply => "/api/session/global/form/{formID}/reply",
            Self::GlobalCancel => "/api/session/global/form/{formID}/cancel",
            Self::SessionList => "/api/session/{sessionID}/form",
            Self::SessionGet => "/api/session/{sessionID}/form/{formID}",
            Self::SessionState => "/api/session/{sessionID}/form/{formID}/state",
            Self::SessionReply => "/api/session/{sessionID}/form/{formID}/reply",
            Self::SessionCancel => "/api/session/{sessionID}/form/{formID}/cancel",
        }
    }

    pub fn method(self) -> Method {
        match self {
            Self::RequestList
            | Self::GlobalGet
            | Self::GlobalState
            | Self::SessionList
            | Self::SessionGet
            | Self::SessionState => Method::Get,
            Self::GlobalReply | Self::GlobalCancel | Self::SessionReply | Self::SessionCancel => {
                Method::Post
            }
        }
    }
}

/// Permission request, reply, and sandbox grant operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PermissionOperation {
    /// `v2.permission.request.list` — pending asks across sessions.
    RequestList,
    SandboxGrantList,
    SandboxGrantRevoke,
    /// `v2.session.permission.list` — pending asks in one session.
    SessionList,
    /// `v2.session.permission.create` — create one durable ask.
    SessionCreate,
    /// `v2.session.permission.get`
    SessionGet,
    /// `v2.session.permission.reply` — all four reply scopes share one route.
    SessionReply,
}

impl PermissionOperation {
    /// The frozen or approved-extension `operationId`.
    pub fn operation_id(self) -> &'static str {
        match self {
            Self::RequestList => "v2.permission.request.list",
            Self::SandboxGrantList => "grapt.sandbox.grants.list",
            Self::SandboxGrantRevoke => "grapt.sandbox.grants.revoke",
            Self::SessionList => "v2.session.permission.list",
            Self::SessionCreate => "v2.session.permission.create",
            Self::SessionGet => "v2.session.permission.get",
            Self::SessionReply => "v2.session.permission.reply",
        }
    }

    /// The frozen or approved-extension templated path.
    pub fn template(self) -> &'static str {
        match self {
            Self::RequestList => "/api/permission/request",
            Self::SandboxGrantList => "/api/session/{sessionID}/sandbox-grants",
            Self::SandboxGrantRevoke => "/api/session/{sessionID}/sandbox-grants/revoke",
            Self::SessionList | Self::SessionCreate => "/api/session/{sessionID}/permission",
            Self::SessionGet => "/api/session/{sessionID}/permission/{requestID}",
            Self::SessionReply => "/api/session/{sessionID}/permission/{requestID}/reply",
        }
    }

    pub fn method(self) -> Method {
        match self {
            Self::RequestList | Self::SandboxGrantList | Self::SessionList | Self::SessionGet => {
                Method::Get
            }
            Self::SandboxGrantRevoke | Self::SessionCreate | Self::SessionReply => Method::Post,
        }
    }
}

/// MCP server discovery, inspection, authentication, and configuration operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum McpOperation {
    /// `v2.mcp.list` — the configured MCP servers and their connection status.
    ///
    /// Read-only: this client shows the connection truth it is given. The
    /// connect and disconnect routes are separate operations it does not name.
    List,
    /// Native read-only MCP tool inspection.
    Inspect,
    /// Native authenticated MCP sign-in and sign-out.
    Auth,
    Content,
    /// Native persistent user MCP enablement.
    Configuration,
    /// Native location-scoped connection retirement and refresh.
    Reconnect,
    /// Native preview of one exact project-server approval.
    Approval,
    /// `v2.mcp.add` — register one MCP server for one Session, or for a folder.
    Add,
    /// Native exact set of the MCP servers one Session's clients registered.
    Replace,
    /// Native list of each MCP server's persistent user enablement.
    ConfigurationList,
}

impl McpOperation {
    /// The frozen or approved-extension `operationId`.
    pub fn operation_id(self) -> &'static str {
        match self {
            Self::List => "v2.mcp.list",
            Self::Inspect => "grapt.mcp.inspect",
            Self::Auth => "grapt.mcp.auth",
            Self::Content => "grapt.mcp.content",
            Self::Configuration => "grapt.mcp.configuration",
            Self::Reconnect => "grapt.mcp.reconnect",
            Self::Approval => "grapt.mcp.approval",
            Self::Add => "v2.mcp.add",
            Self::Replace => "grapt.mcp.replace",
            Self::ConfigurationList => "grapt.mcp.configuration.list",
        }
    }

    /// The frozen or approved-extension templated path.
    pub fn template(self) -> &'static str {
        match self {
            Self::List | Self::Replace => "/api/mcp",
            Self::Inspect => "/api/mcp/inspect",
            Self::Auth => "/api/mcp/{server}/auth",
            Self::Content => "/api/mcp/{server}/content",
            Self::Configuration => "/api/mcp/{server}/configuration",
            Self::Reconnect => "/api/mcp/{server}/reconnect",
            Self::Approval => "/api/mcp/{server}/approval",
            Self::Add => "/api/mcp/{server}",
            Self::ConfigurationList => "/api/mcp/configuration",
        }
    }

    pub fn method(self) -> Method {
        match self {
            Self::List | Self::Inspect | Self::Approval | Self::ConfigurationList => Method::Get,
            Self::Auth | Self::Content | Self::Configuration | Self::Reconnect => Method::Post,
            Self::Add | Self::Replace => Method::Put,
        }
    }
}
