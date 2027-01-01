//! Dispatches the contract double's wire requests to its route handlers.

use super::ContractDouble;
use crate::contract::{
    CatalogOperation, FormOperation, IntegrationOperation, McpOperation, Operation,
    PermissionOperation, SessionOperation,
};
use crate::transport::{Transport, TransportError, WireRequest, WireResponse};

impl Transport for ContractDouble {
    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive dispatch over every contract operation reads best in one place"
    )]
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        match request.operation() {
            Operation::Integration(IntegrationOperation::List)
            | Operation::Integration(IntegrationOperation::KeyConnect)
            | Operation::Integration(IntegrationOperation::OAuthConnect)
            | Operation::Integration(IntegrationOperation::OAuthStatus)
            | Operation::Integration(IntegrationOperation::OAuthCancel)
            | Operation::Integration(IntegrationOperation::OAuthComplete)
            | Operation::Integration(IntegrationOperation::CredentialRename)
            | Operation::Integration(IntegrationOperation::CredentialRemove) => Ok(empty(501)),
            Operation::Session(SessionOperation::InstructionInspect) => {
                self.inspect_instructions(request)
            }
            Operation::Session(SessionOperation::Context) => {
                Ok(refusal(501, b"the contract double measures no context"))
            }
            Operation::Session(SessionOperation::Fork) => Ok(refusal(
                501,
                b"the contract double has no durable fork source",
            )),
            Operation::Catalog(CatalogOperation::WorkspaceWorktree) => Ok(refusal(
                501,
                b"the contract double has no checkout filesystem",
            )),
            Operation::Session(SessionOperation::SandboxWorktreeConfigGet)
            | Operation::Session(SessionOperation::SandboxWorktreeConfigCreate) => Ok(refusal(
                501,
                b"the contract double has no sandbox filesystem",
            )),
            Operation::Catalog(CatalogOperation::UsageDays) => {
                Ok(refusal(501, b"the contract double keeps no usage history"))
            }
            Operation::Permission(PermissionOperation::SandboxGrantList)
            | Operation::Permission(PermissionOperation::SandboxGrantRevoke) => Ok(refusal(
                501,
                b"the contract double has no contained commands or sandbox grants",
            )),
            Operation::Session(SessionOperation::Shell) => Ok(refusal(
                501,
                b"the contract double has no shell to run commands in",
            )),
            Operation::Session(SessionOperation::UndoPreview)
            | Operation::Session(SessionOperation::Undo)
            | Operation::Session(SessionOperation::RedoPreview)
            | Operation::Session(SessionOperation::Redo) => {
                Ok(refusal(409, b"the contract double has no patch filesystem"))
            }
            Operation::Session(SessionOperation::RewindPreview)
            | Operation::Session(SessionOperation::Rewind) => self.rewind_route(request),
            Operation::Session(SessionOperation::Reconcile) => self.reconcile_route(request),
            Operation::Session(SessionOperation::PresetGet)
            | Operation::Session(SessionOperation::PresetSelect) => self.preset_route(request),
            Operation::Catalog(CatalogOperation::CommandList)
            | Operation::Catalog(CatalogOperation::CommandInspect) => self.command_route(request),
            Operation::HealthGet => Self::ok(serde_json::json!({"status": "ok"})),
            Operation::Catalog(CatalogOperation::WorkspaceDiff)
            | Operation::Catalog(CatalogOperation::ProjectList)
            | Operation::Catalog(CatalogOperation::ProjectCurrent)
            | Operation::Catalog(CatalogOperation::AgentList)
            | Operation::Catalog(CatalogOperation::ModelList)
            | Operation::Catalog(CatalogOperation::ModelDefault) => self.catalog_route(request),
            Operation::Catalog(CatalogOperation::ProviderList) => self.provider_route(request),
            Operation::Mcp(McpOperation::List) | Operation::Mcp(McpOperation::Inspect) => {
                self.mcp_route(request)
            }
            Operation::Session(SessionOperation::Delete) => self.delete_session(request),
            Operation::Session(SessionOperation::Rename) => self.rename_session(request),
            Operation::Session(SessionOperation::AgentSelect) => self.select_agent_route(request),
            Operation::Session(SessionOperation::ModelSelect) => self.select_model_route(request),
            Operation::Form(FormOperation::GlobalGet)
            | Operation::Form(FormOperation::GlobalState)
            | Operation::Form(FormOperation::GlobalReply)
            | Operation::Form(FormOperation::GlobalCancel) => Ok(empty(404)),
            Operation::Form(FormOperation::RequestList) => self.form_requests_route(request),
            Operation::Form(FormOperation::SessionList) => self.session_forms_route(request),
            Operation::Session(SessionOperation::List) => match self.session_page() {
                Ok(body) => Ok(WireResponse { status: 200, body }),
                Err(_) => Ok(WireResponse {
                    status: 500,
                    body: Vec::new(),
                }),
            },
            Operation::Session(SessionOperation::Create) => self.create_session_route(request),
            Operation::Session(SessionOperation::Get) => self.get_session_route(request),
            Operation::Session(SessionOperation::MessageList) => self.message_list_route(request),
            Operation::Session(SessionOperation::PendingList) => self.pending_route(request),
            Operation::Session(SessionOperation::Prompt) => self.prompt_route(request),
            Operation::Session(SessionOperation::Interrupt) => self.interrupt_route(request),
            Operation::Session(SessionOperation::Compact) => self.compact_route(request),
            Operation::Session(SessionOperation::SubagentModelGet) => {
                self.subagent_model_route(request)
            }
            Operation::Permission(PermissionOperation::RequestList) => {
                self.permission_requests_route()
            }
            Operation::Permission(PermissionOperation::SessionList) => {
                self.session_permissions_route(request)
            }
            Operation::Permission(PermissionOperation::SessionCreate) => {
                self.create_permission_route(request)
            }
            Operation::Permission(PermissionOperation::SessionGet) => {
                self.get_permission_route(request)
            }
            Operation::Permission(PermissionOperation::SessionReply) => {
                self.reply_permission_route(request)
            }
            Operation::Form(FormOperation::SessionGet)
            | Operation::Form(FormOperation::SessionState) => self.get_form_route(request),
            Operation::Form(FormOperation::SessionReply)
            | Operation::Form(FormOperation::SessionCancel) => self.settle_form_route(request),
            Operation::Mcp(McpOperation::Content)
            | Operation::Mcp(McpOperation::Auth)
            | Operation::Mcp(McpOperation::Configuration)
            | Operation::Mcp(McpOperation::Reconnect)
            | Operation::Mcp(McpOperation::Approval)
            | Operation::Catalog(CatalogOperation::ClaudePlugin)
            | Operation::Session(SessionOperation::SideQuestion)
            | Operation::Session(SessionOperation::Active)
            | Operation::Session(SessionOperation::MessageGet)
            | Operation::Catalog(CatalogOperation::SkillList)
            | Operation::Mcp(McpOperation::Add)
            | Operation::Mcp(McpOperation::Replace)
            | Operation::Mcp(McpOperation::ConfigurationList)
            | Operation::Catalog(CatalogOperation::HookImport)
            | Operation::Session(SessionOperation::CapabilityPut)
            | Operation::Session(SessionOperation::InstructionEntryPut)
            | Operation::Integration(IntegrationOperation::AuthStatus)
            | Operation::Integration(IntegrationOperation::EnvConnect)
            | Operation::Integration(IntegrationOperation::OAuthChallenge) => Ok(empty(501)),
            Operation::EventSubscribe => Ok(empty(200)),
            Operation::Session(SessionOperation::Snapshot) => self.snapshot_route(request),
        }
    }
}

fn empty(status: u16) -> WireResponse {
    WireResponse {
        status,
        body: Vec::new(),
    }
}

fn refusal(status: u16, body: &[u8]) -> WireResponse {
    WireResponse {
        status,
        body: body.to_vec(),
    }
}
