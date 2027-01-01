//! Bounded decoding of authenticated HTTP requests into the typed application port.

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;

use super::{invalid_request_response, launch_header, location_headers, Endpoint};
use crate::wire::{
    application::ApplicationRequest,
    query::{self, QueryError},
    WireId,
};

#[path = "routes_request/session.rs"]
mod session;
#[path = "routes_request/workspace.rs"]
mod workspace;

use session::{
    decode_form_target, decode_permissions, decode_session_config, decode_session_config_body,
    decode_session_forms, decode_session_turn_body, decode_session_turns,
};
use workspace::{
    decode_catalog, decode_host_and_instructions, decode_host_control, decode_instruction_entry,
    decode_mcp_server_request, decode_workspace_and_mcp,
};
enum HostInstructionEndpoint {
    HostInput,
    SessionCapabilityPut,
    InstructionEntryList,
    InstructionInspect,
    SessionContext,
}

enum HostControlEndpoint {
    NoticeBinding,
    Notice,
    NativeMailResume,
}

enum InstructionEntryEndpoint {
    InstructionEntryPut,
    InstructionEntryRemove,
}

enum WorkspaceMcpEndpoint {
    IntegrationList,
    PluginList,
    WorkspaceDiff,
    WorkspaceWorktree,
    McpInspect,
    McpList,
    McpReplace,
    McpConfigurationList,
    McpResources,
    HookImport,
}

enum McpServerEndpoint {
    Add,
    Approval,
    Configuration,
    Reconnect,
    Auth,
    Content,
}

enum CatalogEndpoint {
    ShellList,
    UsageDays,
    QuestionRequestList,
    FormRequestList,
    ReferenceList,
    CommandInspect,
    CommandList,
    SkillList,
    LocationGet,
    ProjectList,
    ProjectCurrent,
    ProviderList,
    ModelList,
    ModelDefault,
    AgentList,
}

enum SessionConfigEndpoint {
    List,
    Active,
    Create,
    PresetGet,
    SandboxWorktreeConfigGet,
    SubagentModelGet,
    SubagentModelClear,
    Get,
    Delete,
}

enum SessionConfigBodyEndpoint {
    SessionRename,
    SessionAgentSelect,
    SessionModelSelect,
    SessionPresetSelect,
    SessionSandboxWorktreeConfigCreate,
    SessionSubagentModelSet,
    SideQuestion,
    SessionFork,
}

enum SessionFormEndpoint {
    FormList,
    PendingList,
    FormCreate,
}

enum FormTargetEndpoint {
    Get,
    State,
    Reply,
    Cancel,
}

enum SessionTurnEndpoint {
    Messages,
    Message,
    Snapshot,
}

enum SessionTurnBodyEndpoint {
    Prompt,
    Interrupt,
    RewindPreview,
    Rewind,
    Reconcile,
    UndoPreview,
    Undo,
    RedoPreview,
    Redo,
    Shell,
    Compact,
}

enum PermissionEndpoint {
    PermissionList,
    SandboxGrantList,
    SandboxGrantRevoke,
    PermissionSavedList,
    SessionPermissionCreate,
    SessionPermissionList,
    SessionPermissionGet,
    SessionPermissionReply,
}

enum GroupedEndpoint {
    HostInstruction(HostInstructionEndpoint),
    HostControl(HostControlEndpoint),
    InstructionEntry(InstructionEntryEndpoint),
    WorkspaceMcp(WorkspaceMcpEndpoint),
    McpServer(McpServerEndpoint),
    Catalog(CatalogEndpoint),
    SessionConfig(SessionConfigEndpoint),
    SessionConfigBody(SessionConfigBodyEndpoint),
    SessionForm(SessionFormEndpoint),
    FormTarget(FormTargetEndpoint),
    SessionTurn(SessionTurnEndpoint),
    SessionTurnBody(SessionTurnBodyEndpoint),
    Permission(PermissionEndpoint),
}

fn group_endpoint(endpoint: Endpoint) -> GroupedEndpoint {
    use self::{
        CatalogEndpoint as Cat, Endpoint as E, FormTargetEndpoint as Ft, GroupedEndpoint as G,
        HostControlEndpoint as Hc, HostInstructionEndpoint as Hi, InstructionEntryEndpoint as Ie,
        McpServerEndpoint as Ms, PermissionEndpoint as Pm, SessionConfigBodyEndpoint as Scb,
        SessionConfigEndpoint as Sc, SessionFormEndpoint as Sf, SessionTurnBodyEndpoint as Stb,
        SessionTurnEndpoint as St, WorkspaceMcpEndpoint as Wm,
    };
    match endpoint {
        E::HostInput => G::HostInstruction(Hi::HostInput),
        E::SessionCapabilityPut => G::HostInstruction(Hi::SessionCapabilityPut),
        E::InstructionEntryList => G::HostInstruction(Hi::InstructionEntryList),
        E::InstructionInspect => G::HostInstruction(Hi::InstructionInspect),
        E::SessionContext => G::HostInstruction(Hi::SessionContext),
        E::HostNoticeBinding => G::HostControl(Hc::NoticeBinding),
        E::HostNotice => G::HostControl(Hc::Notice),
        E::HostNativeMailResume => G::HostControl(Hc::NativeMailResume),
        E::InstructionEntryPut => G::InstructionEntry(Ie::InstructionEntryPut),
        E::InstructionEntryRemove => G::InstructionEntry(Ie::InstructionEntryRemove),
        E::IntegrationList => G::WorkspaceMcp(Wm::IntegrationList),
        E::PluginList => G::WorkspaceMcp(Wm::PluginList),
        E::WorkspaceDiff => G::WorkspaceMcp(Wm::WorkspaceDiff),
        E::WorkspaceWorktree => G::WorkspaceMcp(Wm::WorkspaceWorktree),
        E::McpInspect => G::WorkspaceMcp(Wm::McpInspect),
        E::McpList => G::WorkspaceMcp(Wm::McpList),
        E::McpReplace => G::WorkspaceMcp(Wm::McpReplace),
        E::McpConfigurationList => G::WorkspaceMcp(Wm::McpConfigurationList),
        E::McpResources => G::WorkspaceMcp(Wm::McpResources),
        E::HookImport => G::WorkspaceMcp(Wm::HookImport),
        E::McpAdd => G::McpServer(Ms::Add),
        E::McpApproval => G::McpServer(Ms::Approval),
        E::McpConfiguration => G::McpServer(Ms::Configuration),
        E::McpReconnect => G::McpServer(Ms::Reconnect),
        E::McpAuth => G::McpServer(Ms::Auth),
        E::McpContent => G::McpServer(Ms::Content),
        E::ShellList => G::Catalog(Cat::ShellList),
        E::UsageDays => G::Catalog(Cat::UsageDays),
        E::QuestionRequestList => G::Catalog(Cat::QuestionRequestList),
        E::FormRequestList => G::Catalog(Cat::FormRequestList),
        E::ReferenceList => G::Catalog(Cat::ReferenceList),
        E::CommandInspect => G::Catalog(Cat::CommandInspect),
        E::CommandList => G::Catalog(Cat::CommandList),
        E::SkillList => G::Catalog(Cat::SkillList),
        E::LocationGet => G::Catalog(Cat::LocationGet),
        E::ProjectList => G::Catalog(Cat::ProjectList),
        E::ProjectCurrent => G::Catalog(Cat::ProjectCurrent),
        E::ProviderList => G::Catalog(Cat::ProviderList),
        E::ModelList => G::Catalog(Cat::ModelList),
        E::ModelDefault => G::Catalog(Cat::ModelDefault),
        E::AgentList => G::Catalog(Cat::AgentList),
        E::SessionList => G::SessionConfig(Sc::List),
        E::SessionActive => G::SessionConfig(Sc::Active),
        E::SessionCreate => G::SessionConfig(Sc::Create),
        E::SessionPresetGet => G::SessionConfig(Sc::PresetGet),
        E::SessionSandboxWorktreeConfigGet => G::SessionConfig(Sc::SandboxWorktreeConfigGet),
        E::SessionSubagentModelGet => G::SessionConfig(Sc::SubagentModelGet),
        E::SessionSubagentModelClear => G::SessionConfig(Sc::SubagentModelClear),
        E::SessionGet => G::SessionConfig(Sc::Get),
        E::SessionDelete => G::SessionConfig(Sc::Delete),
        E::SessionRename => G::SessionConfigBody(Scb::SessionRename),
        E::SessionAgentSelect => G::SessionConfigBody(Scb::SessionAgentSelect),
        E::SessionModelSelect => G::SessionConfigBody(Scb::SessionModelSelect),
        E::SessionPresetSelect => G::SessionConfigBody(Scb::SessionPresetSelect),
        E::SessionSandboxWorktreeConfigCreate => {
            G::SessionConfigBody(Scb::SessionSandboxWorktreeConfigCreate)
        }
        E::SessionSubagentModelSet => G::SessionConfigBody(Scb::SessionSubagentModelSet),
        E::SideQuestion => G::SessionConfigBody(Scb::SideQuestion),
        E::SessionFork => G::SessionConfigBody(Scb::SessionFork),
        E::SessionFormList => G::SessionForm(Sf::FormList),
        E::SessionPendingList => G::SessionForm(Sf::PendingList),
        E::SessionFormCreate => G::SessionForm(Sf::FormCreate),
        E::SessionFormGet => G::FormTarget(Ft::Get),
        E::SessionFormState => G::FormTarget(Ft::State),
        E::SessionFormReply => G::FormTarget(Ft::Reply),
        E::SessionFormCancel => G::FormTarget(Ft::Cancel),
        E::SessionMessages => G::SessionTurn(St::Messages),
        E::SessionMessage => G::SessionTurn(St::Message),
        E::SessionSnapshot => G::SessionTurn(St::Snapshot),
        E::SessionPrompt => G::SessionTurnBody(Stb::Prompt),
        E::SessionInterrupt => G::SessionTurnBody(Stb::Interrupt),
        E::SessionRewindPreview => G::SessionTurnBody(Stb::RewindPreview),
        E::SessionRewind => G::SessionTurnBody(Stb::Rewind),
        E::SessionReconcile => G::SessionTurnBody(Stb::Reconcile),
        E::SessionUndoPreview => G::SessionTurnBody(Stb::UndoPreview),
        E::SessionUndo => G::SessionTurnBody(Stb::Undo),
        E::SessionRedoPreview => G::SessionTurnBody(Stb::RedoPreview),
        E::SessionRedo => G::SessionTurnBody(Stb::Redo),
        E::SessionShell => G::SessionTurnBody(Stb::Shell),
        E::SessionCompact => G::SessionTurnBody(Stb::Compact),
        E::PermissionList => G::Permission(Pm::PermissionList),
        E::SandboxGrantList => G::Permission(Pm::SandboxGrantList),
        E::SandboxGrantRevoke => G::Permission(Pm::SandboxGrantRevoke),
        E::PermissionSavedList => G::Permission(Pm::PermissionSavedList),
        E::SessionPermissionCreate => G::Permission(Pm::SessionPermissionCreate),
        E::SessionPermissionList => G::Permission(Pm::SessionPermissionList),
        E::SessionPermissionGet => G::Permission(Pm::SessionPermissionGet),
        E::SessionPermissionReply => G::Permission(Pm::SessionPermissionReply),
    }
}

pub(super) async fn request_for(
    endpoint: Endpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    match group_endpoint(endpoint) {
        GroupedEndpoint::HostInstruction(e) => decode_host_and_instructions(e, request).await,
        GroupedEndpoint::HostControl(e) => decode_host_control(e, request).await,
        GroupedEndpoint::InstructionEntry(e) => decode_instruction_entry(e, request).await,
        GroupedEndpoint::WorkspaceMcp(e) => decode_workspace_and_mcp(e, request).await,
        GroupedEndpoint::McpServer(e) => decode_mcp_server_request(e, request).await,
        GroupedEndpoint::Catalog(e) => decode_catalog(e, request).map_err(query_error_response),
        GroupedEndpoint::SessionConfig(e) => decode_session_config(e, request).await,
        GroupedEndpoint::SessionConfigBody(e) => decode_session_config_body(e, request).await,
        GroupedEndpoint::SessionForm(e) => decode_session_forms(e, request).await,
        GroupedEndpoint::FormTarget(e) => decode_form_target(e, request).await,
        GroupedEndpoint::SessionTurn(e) => {
            decode_session_turns(e, request).map_err(query_error_response)
        }
        GroupedEndpoint::SessionTurnBody(e) => decode_session_turn_body(e, request).await,
        GroupedEndpoint::Permission(e) => decode_permissions(e, request).await,
    }
}

fn session_only(request: &Request<Body>) -> Result<WireId<grapt_types::SessionId>, QueryError> {
    no_query(request.uri().query())?;
    session_id(request.uri().path())
}

fn mcp_server_name(path: &str, max_len: usize, reject_control: bool) -> Result<String, QueryError> {
    let encoded = path
        .trim_start_matches('/')
        .split('/')
        .nth(2)
        .ok_or(QueryError::InvalidValue { field: "server" })?;
    let server = query::percent_decode(encoded)?;
    if server.is_empty()
        || server.len() > max_len
        || (reject_control && server.chars().any(char::is_control))
    {
        return Err(QueryError::InvalidValue { field: "server" });
    }
    Ok(server.to_owned())
}

fn no_query(raw: Option<&str>) -> Result<(), QueryError> {
    if raw.is_none_or(str::is_empty) {
        Ok(())
    } else {
        Err(QueryError::UnknownField)
    }
}

fn session_id(path: &str) -> Result<WireId<grapt_types::SessionId>, QueryError> {
    let Some(encoded) = path.trim_start_matches('/').split('/').nth(2) else {
        return Err(QueryError::InvalidValue { field: "sessionID" });
    };
    let decoded = query::percent_decode(encoded)?;
    WireId::parse(decoded).ok_or(QueryError::InvalidValue { field: "sessionID" })
}

fn form_id(path: &str) -> Result<WireId<grapt_types::FormId>, QueryError> {
    let Some(encoded) = path.trim_start_matches('/').split('/').nth(4) else {
        return Err(QueryError::InvalidValue { field: "formID" });
    };
    let decoded = query::percent_decode(encoded)?;
    WireId::parse(decoded).ok_or(QueryError::InvalidValue { field: "formID" })
}

fn message_id(path: &str) -> Result<WireId<grapt_types::MessageId>, QueryError> {
    let Some(encoded) = path.trim_start_matches('/').split('/').nth(4) else {
        return Err(QueryError::InvalidValue { field: "messageID" });
    };
    let decoded = query::percent_decode(encoded)?;
    WireId::parse(decoded).ok_or(QueryError::InvalidValue { field: "messageID" })
}

fn permission_id(path: &str) -> Result<WireId<grapt_types::PermissionId>, QueryError> {
    let Some(encoded) = path.trim_start_matches('/').split('/').nth(4) else {
        return Err(QueryError::InvalidValue { field: "requestID" });
    };
    let decoded = query::percent_decode(encoded)?;
    WireId::parse(decoded).ok_or(QueryError::InvalidValue { field: "requestID" })
}

fn query_error_response(_error: QueryError) -> Response {
    invalid_request_response("invalid query")
}
