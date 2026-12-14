//! Bounded decoding of authenticated HTTP requests into the typed application port.

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;

use super::{invalid_request_response, launch_header, location_headers, Endpoint};
use crate::wire::request_body::{body, fork_body, image_prompt_body};
use crate::wire::{
    self as wire,
    application::ApplicationRequest,
    query::{self, QueryError},
    CompactRequestDto, InterruptRequestDto, PermissionCreateRequestDto, PermissionReplyRequestDto,
    SessionCreateRequestDto, WireId,
};

enum HostInstructionEndpoint {
    HostInput,
    SessionCapabilityPut,
    InstructionEntryList,
    InstructionInspect,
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

async fn decode_host_and_instructions(
    endpoint: HostInstructionEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    match endpoint {
        HostInstructionEndpoint::HostInput => (|| {
            let session = session_only(&request)?;
            let input = message_id(request.uri().path())?;
            Ok(ApplicationRequest::HostControl(
                wire::HostControlRequest::Input { session, input },
            ))
        })()
        .map_err(query_error_response),
        HostInstructionEndpoint::SessionCapabilityPut => {
            let session_id = session_only(&request).map_err(query_error_response)?;
            let request = body::<wire::SessionCapabilityPutDto>(request).await?;
            Ok(ApplicationRequest::SessionCapabilityPut {
                session_id,
                request,
            })
        }
        HostInstructionEndpoint::InstructionEntryList => session_only(&request)
            .map(ApplicationRequest::InstructionEntryList)
            .map_err(query_error_response),
        HostInstructionEndpoint::InstructionInspect => session_only(&request)
            .map(ApplicationRequest::InstructionInspect)
            .map_err(query_error_response),
    }
}

async fn decode_host_control(
    endpoint: HostControlEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session = session_only(&request).map_err(query_error_response)?;
    let control = match endpoint {
        HostControlEndpoint::NoticeBinding => wire::HostControlRequest::Binding { session },
        HostControlEndpoint::NativeMailResume => {
            let request = body::<wire::NativeMailResumeRequestDto>(request).await?;
            wire::HostControlRequest::Resume { session, request }
        }
        HostControlEndpoint::Notice => {
            let request = body::<wire::NativeNoticeRequestDto>(request).await?;
            wire::HostControlRequest::Notice { session, request }
        }
    };
    Ok(ApplicationRequest::HostControl(control))
}

async fn decode_instruction_entry(
    endpoint: InstructionEntryEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session_id = session_only(&request).map_err(query_error_response)?;
    let encoded = request
        .uri()
        .path()
        .trim_start_matches('/')
        .split('/')
        .nth(5)
        .ok_or_else(|| query_error_response(QueryError::InvalidValue { field: "key" }))?;
    let raw = query::percent_decode(encoded).map_err(query_error_response)?;
    let key = wire::InstructionEntryKeyDto::parse(raw)
        .ok_or_else(|| query_error_response(QueryError::InvalidValue { field: "key" }))?;
    match endpoint {
        InstructionEntryEndpoint::InstructionEntryRemove => {
            Ok(ApplicationRequest::InstructionEntryRemove { session_id, key })
        }
        InstructionEntryEndpoint::InstructionEntryPut => {
            let request = body::<wire::InstructionEntryPutDto>(request).await?;
            Ok(ApplicationRequest::InstructionEntryPut {
                session_id,
                key,
                request,
            })
        }
    }
}

async fn decode_workspace_and_mcp(
    endpoint: WorkspaceMcpEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    match endpoint {
        WorkspaceMcpEndpoint::IntegrationList => query::project_current(raw_query)
            .map(ApplicationRequest::IntegrationList)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::PluginList => query::project_current(raw_query)
            .map(ApplicationRequest::PluginList)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::WorkspaceDiff => query::project_current(raw_query)
            .map(ApplicationRequest::WorkspaceDiff)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::WorkspaceWorktree => match query::project_current(raw_query) {
            Ok(query) => body::<wire::WorkspaceWorktreeRequestDto>(request)
                .await
                .map(|request| ApplicationRequest::WorkspaceWorktree { query, request }),
            Err(error) => Err(query_error_response(error)),
        },
        WorkspaceMcpEndpoint::McpInspect => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::McpInspect)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::McpList => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::McpList)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::McpConfigurationList => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::McpConfigurationList)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::McpResources => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::McpResources)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::HookImport => match query::mcp_catalog(raw_query) {
            Ok(query) => body::<wire::HookImportRequestDto>(request)
                .await
                .map(|request| ApplicationRequest::HookImport { query, request }),
            Err(error) => Err(query_error_response(error)),
        },
    }
}

async fn decode_mcp_server_request(
    endpoint: McpServerEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    let (max_len, reject_control) = match endpoint {
        McpServerEndpoint::Add => (1_024, false),
        McpServerEndpoint::Approval
        | McpServerEndpoint::Configuration
        | McpServerEndpoint::Reconnect
        | McpServerEndpoint::Auth
        | McpServerEndpoint::Content => (256, true),
    };
    let server = mcp_server_name(request.uri().path(), max_len, reject_control)
        .map_err(query_error_response)?;
    let query = query::mcp_catalog(raw_query).map_err(query_error_response)?;
    match endpoint {
        McpServerEndpoint::Add => Ok(ApplicationRequest::McpAdd {
            server,
            query,
            request: body::<wire::McpAddRequestDto>(request).await?,
        }),
        McpServerEndpoint::Approval => Ok(ApplicationRequest::McpApproval { server, query }),
        McpServerEndpoint::Configuration => Ok(ApplicationRequest::McpConfiguration {
            server,
            query,
            request: body::<wire::McpConfigurationRequestDto>(request).await?,
        }),
        McpServerEndpoint::Reconnect => Ok(ApplicationRequest::McpReconnect { server, query }),
        McpServerEndpoint::Auth => Ok(ApplicationRequest::McpAuth {
            server,
            query,
            request: body::<wire::McpAuthRequestDto>(request).await?,
        }),
        McpServerEndpoint::Content => Ok(ApplicationRequest::McpContent {
            server,
            query,
            request: body::<wire::McpContentRequestDto>(request).await?,
        }),
    }
}

fn decode_catalog(
    endpoint: CatalogEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, QueryError> {
    let raw_query = request.uri().query();
    match endpoint {
        CatalogEndpoint::ShellList => {
            query::project_current(raw_query).map(ApplicationRequest::ShellList)
        }
        CatalogEndpoint::UsageDays => {
            query::usage_days(raw_query).map(ApplicationRequest::UsageDays)
        }
        CatalogEndpoint::QuestionRequestList => {
            query::project_current(raw_query).map(ApplicationRequest::QuestionRequestList)
        }
        CatalogEndpoint::FormRequestList => {
            query::project_current(raw_query).map(ApplicationRequest::FormRequestList)
        }
        CatalogEndpoint::ReferenceList => {
            query::project_current(raw_query).map(ApplicationRequest::ReferenceList)
        }
        CatalogEndpoint::CommandInspect => {
            query::mcp_catalog(raw_query).map(ApplicationRequest::CommandInspect)
        }
        CatalogEndpoint::CommandList => {
            query::project_current(raw_query).map(ApplicationRequest::CommandList)
        }
        CatalogEndpoint::SkillList => {
            query::project_current(raw_query).map(ApplicationRequest::SkillList)
        }
        CatalogEndpoint::LocationGet => {
            query::project_current(raw_query).map(ApplicationRequest::LocationGet)
        }
        CatalogEndpoint::ProjectList => {
            no_query(raw_query).map(|()| ApplicationRequest::ProjectList)
        }
        CatalogEndpoint::ProjectCurrent => {
            query::project_current(raw_query).map(ApplicationRequest::ProjectCurrent)
        }
        CatalogEndpoint::ProviderList => {
            query::provider_list(raw_query).map(ApplicationRequest::ProviderList)
        }
        CatalogEndpoint::ModelList => {
            query::model_list(raw_query).map(ApplicationRequest::ModelList)
        }
        CatalogEndpoint::ModelDefault => {
            query::model_default(raw_query).map(ApplicationRequest::ModelDefault)
        }
        CatalogEndpoint::AgentList => {
            query::agent_list(raw_query).map(ApplicationRequest::AgentList)
        }
    }
}

async fn decode_session_config(
    endpoint: SessionConfigEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    match endpoint {
        SessionConfigEndpoint::List => query::session_list(raw_query)
            .map(ApplicationRequest::SessionList)
            .map_err(query_error_response),
        SessionConfigEndpoint::Active => no_query(raw_query)
            .map(|()| ApplicationRequest::SessionActive)
            .map_err(query_error_response),
        SessionConfigEndpoint::Create => {
            // Read the launch header BEFORE the body consumes the request, and
            // refuse an unreadable one rather than defaulting it to a windowed
            // launch: a stated headless mode silently read as interactive would
            // arm the close grace against a Session that was meant to run alone.
            match no_query(raw_query).and_then(|()| launch_header::launch(request.headers())) {
                Ok(launch) => body::<SessionCreateRequestDto>(request)
                    .await
                    .map(|request| ApplicationRequest::SessionCreate { request, launch }),
                Err(error) => Err(query_error_response(error)),
            }
        }
        SessionConfigEndpoint::PresetGet => session_only(&request)
            .map(ApplicationRequest::SessionPresetGet)
            .map_err(query_error_response),
        SessionConfigEndpoint::SandboxWorktreeConfigGet => session_only(&request)
            .map(ApplicationRequest::SessionSandboxWorktreeConfigGet)
            .map_err(query_error_response),
        SessionConfigEndpoint::SubagentModelGet => session_only(&request)
            .map(ApplicationRequest::SessionSubagentModelGet)
            .map_err(query_error_response),
        SessionConfigEndpoint::SubagentModelClear => session_only(&request)
            .map(ApplicationRequest::SessionSubagentModelClear)
            .map_err(query_error_response),
        SessionConfigEndpoint::Get => session_only(&request)
            .map(ApplicationRequest::SessionGet)
            .map_err(query_error_response),
        SessionConfigEndpoint::Delete => session_only(&request)
            .map(ApplicationRequest::SessionDelete)
            .map_err(query_error_response),
    }
}

async fn decode_session_config_body(
    endpoint: SessionConfigBodyEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session_id = session_only(&request).map_err(query_error_response)?;
    match endpoint {
        SessionConfigBodyEndpoint::SessionRename => Ok(ApplicationRequest::SessionRename {
            session_id,
            request: body::<wire::SessionRenameRequestDto>(request).await?,
        }),
        SessionConfigBodyEndpoint::SessionAgentSelect => {
            Ok(ApplicationRequest::SessionAgentSelect {
                session_id,
                request: body::<wire::SessionAgentSelectDto>(request).await?,
            })
        }
        SessionConfigBodyEndpoint::SessionModelSelect => {
            Ok(ApplicationRequest::SessionModelSelect {
                session_id,
                request: body::<wire::SessionModelSelectDto>(request).await?,
            })
        }
        SessionConfigBodyEndpoint::SessionPresetSelect => {
            Ok(ApplicationRequest::SessionPresetSelect {
                session_id,
                request: body::<wire::SessionPresetSelectDto>(request).await?,
            })
        }
        SessionConfigBodyEndpoint::SessionSandboxWorktreeConfigCreate => {
            Ok(ApplicationRequest::SessionSandboxWorktreeConfigCreate {
                session_id,
                request: body::<wire::SandboxWorktreeConfigRequestDto>(request).await?,
            })
        }
        SessionConfigBodyEndpoint::SessionSubagentModelSet => {
            Ok(ApplicationRequest::SessionSubagentModelSet {
                session_id,
                request: body::<wire::SessionModelSelectDto>(request).await?,
            })
        }
        SessionConfigBodyEndpoint::SideQuestion => Ok(ApplicationRequest::SideQuestion {
            session_id,
            request: body::<wire::SideQuestionRequestDto>(request).await?,
        }),
        SessionConfigBodyEndpoint::SessionFork => Ok(ApplicationRequest::SessionFork {
            session_id,
            request: fork_body(request).await?,
        }),
    }
}

async fn decode_session_forms(
    endpoint: SessionFormEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    match endpoint {
        SessionFormEndpoint::FormList => session_only(&request)
            .map(ApplicationRequest::SessionFormList)
            .map_err(query_error_response),
        SessionFormEndpoint::PendingList => session_only(&request)
            .map(ApplicationRequest::SessionPendingList)
            .map_err(query_error_response),
        SessionFormEndpoint::FormCreate => {
            let session_id = session_only(&request).map_err(query_error_response)?;
            let request = body::<wire::FormCreateRequestDto>(request).await?;
            Ok(ApplicationRequest::SessionFormCreate {
                session_id,
                request,
            })
        }
    }
}

async fn decode_form_target(
    endpoint: FormTargetEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    let is_global = request
        .uri()
        .path()
        .starts_with("/api/session/global/form/");
    if is_global {
        let query = location_headers::global_form(raw_query, request.headers())
            .map_err(query_error_response)?;
        let form_id = form_id(request.uri().path()).map_err(query_error_response)?;
        return match endpoint {
            FormTargetEndpoint::Get => Ok(ApplicationRequest::GlobalFormGet { form_id, query }),
            FormTargetEndpoint::State => Ok(ApplicationRequest::GlobalFormState { form_id, query }),
            FormTargetEndpoint::Reply => Ok(ApplicationRequest::GlobalFormReply {
                form_id,
                query,
                request: body::<wire::FormReplyRequestDto>(request).await?,
            }),
            // Cancel carries no payload in the frozen contract, so it must not
            // read a body: requiring one would refuse the only call a client makes.
            FormTargetEndpoint::Cancel => {
                Ok(ApplicationRequest::GlobalFormCancel { form_id, query })
            }
        };
    }
    let session_id = session_only(&request).map_err(query_error_response)?;
    let form_id = form_id(request.uri().path()).map_err(query_error_response)?;
    match endpoint {
        FormTargetEndpoint::Get => Ok(ApplicationRequest::SessionFormGet {
            session_id,
            form_id,
        }),
        FormTargetEndpoint::State => Ok(ApplicationRequest::SessionFormState {
            session_id,
            form_id,
        }),
        FormTargetEndpoint::Reply => Ok(ApplicationRequest::SessionFormReply {
            session_id,
            form_id,
            request: body::<wire::FormReplyRequestDto>(request).await?,
        }),
        FormTargetEndpoint::Cancel => Ok(ApplicationRequest::SessionFormCancel {
            session_id,
            form_id,
        }),
    }
}

fn decode_session_turns(
    endpoint: SessionTurnEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, QueryError> {
    match endpoint {
        SessionTurnEndpoint::Messages => (|| {
            let session_id = session_id(request.uri().path())?;
            let (query, view) = query::message_list(request.uri().query())?;
            Ok(ApplicationRequest::SessionMessages {
                session_id,
                query,
                view,
            })
        })(),
        SessionTurnEndpoint::Message => (|| {
            let session_id = session_only(&request)?;
            let message_id = message_id(request.uri().path())?;
            Ok(ApplicationRequest::SessionMessage {
                session_id,
                message_id,
            })
        })(),
        SessionTurnEndpoint::Snapshot => session_only(&request)
            .map(|session_id| ApplicationRequest::SessionSnapshot { session_id }),
    }
}

async fn decode_session_turn_body(
    endpoint: SessionTurnBodyEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session_id = session_only(&request).map_err(query_error_response)?;
    match endpoint {
        SessionTurnBodyEndpoint::Prompt => Ok(ApplicationRequest::SessionPrompt {
            session_id,
            request: image_prompt_body(request).await?,
        }),
        SessionTurnBodyEndpoint::Interrupt => Ok(ApplicationRequest::SessionInterrupt {
            session_id,
            request: body::<InterruptRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::RewindPreview => Ok(ApplicationRequest::SessionRewindPreview {
            session_id,
            request: body::<wire::SessionRewindPreviewRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::Rewind => Ok(ApplicationRequest::SessionRewind {
            session_id,
            request: body::<wire::SessionRewindRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::Reconcile => Ok(ApplicationRequest::SessionReconcile {
            session_id,
            request: body::<wire::SessionReconcileRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::UndoPreview => Ok(ApplicationRequest::SessionUndoPreview {
            session_id,
            request: body::<wire::SessionUndoPreviewRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::Undo => Ok(ApplicationRequest::SessionUndo {
            session_id,
            request: body::<wire::SessionUndoRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::RedoPreview => Ok(ApplicationRequest::SessionRedoPreview {
            session_id,
            request: body::<wire::SessionUndoPreviewRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::Redo => Ok(ApplicationRequest::SessionRedo {
            session_id,
            request: body::<wire::SessionUndoRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::Shell => Ok(ApplicationRequest::SessionShell {
            session_id,
            request: body::<wire::SessionShellRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::Compact => Ok(ApplicationRequest::SessionCompact {
            session_id,
            request: body::<CompactRequestDto>(request).await?,
        }),
    }
}

async fn decode_permissions(
    endpoint: PermissionEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    match endpoint {
        PermissionEndpoint::PermissionList => query::permission_list(raw_query)
            .map(ApplicationRequest::PermissionList)
            .map_err(query_error_response),
        PermissionEndpoint::SandboxGrantList => session_only(&request)
            .map(ApplicationRequest::SandboxGrantList)
            .map_err(query_error_response),
        PermissionEndpoint::SandboxGrantRevoke => {
            let session = session_only(&request).map_err(query_error_response)?;
            let request = body::<wire::SandboxGrantDto>(request).await?;
            Ok(ApplicationRequest::SandboxGrantRevoke { session, request })
        }
        PermissionEndpoint::PermissionSavedList => query::saved_permission_project(raw_query)
            .map(ApplicationRequest::PermissionSavedList)
            .map_err(query_error_response),
        PermissionEndpoint::SessionPermissionCreate => {
            let session_id = session_only(&request).map_err(query_error_response)?;
            let request = body::<PermissionCreateRequestDto>(request).await?;
            Ok(ApplicationRequest::SessionPermissionCreate {
                session_id,
                request,
            })
        }
        PermissionEndpoint::SessionPermissionList => session_only(&request)
            .map(ApplicationRequest::SessionPermissionList)
            .map_err(query_error_response),
        PermissionEndpoint::SessionPermissionGet => (|| {
            let session_id = session_only(&request)?;
            let request_id = permission_id(request.uri().path())?;
            Ok(ApplicationRequest::SessionPermissionGet {
                session_id,
                request_id,
            })
        })()
        .map_err(query_error_response),
        PermissionEndpoint::SessionPermissionReply => {
            let session_id = session_only(&request).map_err(query_error_response)?;
            let request_id = permission_id(request.uri().path()).map_err(query_error_response)?;
            let request = body::<PermissionReplyRequestDto>(request).await?;
            Ok(ApplicationRequest::SessionPermissionReply {
                session_id,
                request_id,
                request,
            })
        }
    }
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
