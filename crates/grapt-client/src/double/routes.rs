//! Dispatches the contract double's wire requests to its route handlers.

use super::ContractDouble;
use crate::contract::Operation;
use crate::transport::{Transport, TransportError, WireRequest, WireResponse};

impl Transport for ContractDouble {
    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive dispatch over every contract operation reads best in one place"
    )]
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        match request.operation() {
            Operation::IntegrationList
            | Operation::IntegrationKeyConnect
            | Operation::IntegrationOAuthConnect
            | Operation::IntegrationOAuthStatus
            | Operation::IntegrationOAuthCancel
            | Operation::IntegrationOAuthComplete
            | Operation::CredentialRename
            | Operation::CredentialRemove => Ok(empty(501)),
            Operation::InstructionInspect => self.inspect_instructions(request),
            Operation::SessionFork => Ok(refusal(
                501,
                b"the contract double has no durable fork source",
            )),
            Operation::WorkspaceWorktree => Ok(refusal(
                501,
                b"the contract double has no checkout filesystem",
            )),
            Operation::SessionSandboxWorktreeConfigGet
            | Operation::SessionSandboxWorktreeConfigCreate => Ok(refusal(
                501,
                b"the contract double has no sandbox filesystem",
            )),
            Operation::UsageDays => Ok(refusal(501, b"the contract double keeps no usage history")),
            Operation::SandboxGrantList | Operation::SandboxGrantRevoke => Ok(refusal(
                501,
                b"the contract double has no contained commands or sandbox grants",
            )),
            Operation::SessionShell => Ok(refusal(
                501,
                b"the contract double has no shell to run commands in",
            )),
            Operation::SessionUndoPreview
            | Operation::SessionUndo
            | Operation::SessionRedoPreview
            | Operation::SessionRedo => {
                Ok(refusal(409, b"the contract double has no patch filesystem"))
            }
            Operation::SessionRewindPreview | Operation::SessionRewind => {
                self.rewind_route(request)
            }
            Operation::SessionReconcile => self.reconcile_route(request),
            Operation::SessionPresetGet | Operation::SessionPresetSelect => {
                self.preset_route(request)
            }
            Operation::CommandList | Operation::CommandInspect => self.command_route(request),
            Operation::HealthGet => Self::ok(serde_json::json!({"status": "ok"})),
            Operation::WorkspaceDiff
            | Operation::ProjectList
            | Operation::ProjectCurrent
            | Operation::AgentList
            | Operation::ModelList
            | Operation::ModelDefault => self.catalog_route(request),
            Operation::ProviderList => self.provider_route(request),
            Operation::McpList | Operation::McpInspect => self.mcp_route(request),
            Operation::SessionDelete => self.delete_session(request),
            Operation::SessionRename => self.rename_session(request),
            Operation::SessionAgentSelect => self.select_agent_route(request),
            Operation::SessionModelSelect => self.select_model_route(request),
            Operation::GlobalFormGet
            | Operation::GlobalFormState
            | Operation::GlobalFormReply
            | Operation::GlobalFormCancel => Ok(empty(404)),
            Operation::FormRequestList => self.form_requests_route(request),
            Operation::SessionFormList => self.session_forms_route(request),
            Operation::SessionList => match self.session_page() {
                Ok(body) => Ok(WireResponse { status: 200, body }),
                Err(_) => Ok(WireResponse {
                    status: 500,
                    body: Vec::new(),
                }),
            },
            Operation::SessionCreate => self.create_session_route(request),
            Operation::SessionGet => self.get_session_route(request),
            Operation::MessageList => self.message_list_route(request),
            Operation::SessionPendingList => self.pending_route(request),
            Operation::SessionPrompt => self.prompt_route(request),
            Operation::SessionInterrupt => self.interrupt_route(request),
            Operation::SessionCompact => self.compact_route(request),
            Operation::SessionSubagentModelGet => self.subagent_model_route(request),
            Operation::PermissionRequestList => self.permission_requests_route(),
            Operation::SessionPermissionList => self.session_permissions_route(request),
            Operation::SessionPermissionCreate => self.create_permission_route(request),
            Operation::SessionPermissionGet => self.get_permission_route(request),
            Operation::SessionPermissionReply => self.reply_permission_route(request),
            Operation::SessionFormGet | Operation::SessionFormState => self.get_form_route(request),
            Operation::SessionFormReply | Operation::SessionFormCancel => {
                self.settle_form_route(request)
            }
            Operation::McpContent
            | Operation::McpAuth
            | Operation::McpConfiguration
            | Operation::McpReconnect
            | Operation::McpApproval
            | Operation::ClaudePlugin
            | Operation::SideQuestion
            | Operation::SessionActive
            | Operation::SessionMessageGet
            | Operation::SkillList
            | Operation::McpAdd
            | Operation::McpConfigurationList
            | Operation::HookImport
            | Operation::SessionCapabilityPut
            | Operation::InstructionEntryPut
            | Operation::AuthStatus
            | Operation::IntegrationEnvConnect
            | Operation::IntegrationOAuthChallenge => Ok(empty(501)),
            Operation::EventSubscribe => Ok(empty(200)),
            Operation::SessionSnapshot => self.snapshot_route(request),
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
