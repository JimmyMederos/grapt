//! Tool policy screening, effect preparation, and PermissionRequest hooks.

use grapt_runtime::BoundedToolInput;
use grapt_types::{ToolCallId, ToolFailureReason, ToolTerminalOutcome};

use super::authorize::PreparedCall;
use crate::tools::{
    codemode, contained, diagnostics, ephemeral, hook_decision, lock, memory, plan_mode,
    prepare_effect_with_plugins, sandbox, sandbox_access, schema, EffectTarget,
    PermissionToolRunner, PreparationError, PreparedEffect, ToolRunOptions, EXECUTE_TOOL,
    EXEC_COMMAND, SANDBOX_ACCESS_TOOL, SHELL_TOOL, WRITE_STDIN,
};

impl PermissionToolRunner {
    pub(in crate::tools) async fn prepare_and_authorize(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
        options: ToolRunOptions,
        nested: Option<grapt_runtime::NestedTools>,
    ) -> ToolTerminalOutcome {
        if !self.approvals.policy.permits_agent_tool(&tool) {
            return self
                .early_failure(
                    &tool,
                    ToolFailureReason::AuthorityUnavailable,
                    "tool is excluded by this agent or an ancestor's tool list".to_owned(),
                )
                .await;
        }
        if self.workspace.ephemeral {
            if let Err(detail) = ephemeral::ensure_supported(&tool) {
                return self
                    .early_failure(&tool, ToolFailureReason::EffectFailed, detail.to_string())
                    .await;
            }
        }
        // Every published MCP or plugin tool keeps its original schema on
        // ordinary model calls as well as CodeMode/machine-output calls.
        if let Err(error) = schema::validate_published(&self.published, &tool, input.as_bytes()) {
            if options.hook.input.is_some() {
                return self.rejected_hook_input(&tool, error).await;
            }
            return self
                .early_failure(
                    &tool,
                    ToolFailureReason::EffectFailed,
                    format!("tool input does not match its published schema: {error}"),
                )
                .await;
        }
        let preparation = self.prepare_tool_effect(&tool, &input, nested).await;
        let mut prepared = match preparation {
            Ok(prepared) => prepared,
            Err(error) => {
                return self
                    .preparation_failure(&tool, options.hook.input.is_some(), error)
                    .await;
            }
        };
        if self.approvals.policy.denies_memory_write() && prepared.action == "memory.write" {
            return self
                .early_failure(
                    &tool,
                    ToolFailureReason::AuthorityUnavailable,
                    "memory.write is denied by the agent permission policy; do not repeat the call"
                        .to_owned(),
                )
                .await;
        }
        if let EffectTarget::TerminalExec(spec) = &mut prepared.target {
            if let Err(error) = self.workspace.terminals.prepare_grants(&self.project, spec) {
                return self
                    .early_failure(
                        &tool,
                        ToolFailureReason::AuthorityUnavailable,
                        error.to_string(),
                    )
                    .await;
            }
        }
        self.authorize_with_hooks(attempt, call, tool, input, options, prepared)
            .await
    }

    async fn prepare_tool_effect(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        nested: Option<grapt_runtime::NestedTools>,
    ) -> Result<PreparedEffect, PreparationError> {
        if self.planning() && tool == SHELL_TOOL {
            plan_mode::prepare_git(&self.workspace.root, input)
        } else if self.planning() && tool == memory::TOOL {
            memory::prepare(&self.workspace.root, input, true)
        } else if self.workspace.ephemeral {
            ephemeral::prepare(
                &self.workspace.root,
                self.extensions.plugins.service_root(),
                tool,
                input,
                &self.workspace.credential_environment,
                &self.scope.session,
                lock(&self.approvals.permissions).msys_session_granted(&self.scope.session)
                    || self.approvals.policy.preset == grapt_permission::preset::Preset::Bypass,
            )
        } else if tool == WRITE_STDIN {
            self.workspace
                .terminals
                .prepare_stdin(&self.workspace.root, &self.scope.session, input)
                .await
                .map_err(PreparationError::native)
        } else if tool == diagnostics::navigation::TOOL {
            self.prepare_lsp(input).await
        } else if tool == EXECUTE_TOOL {
            codemode::prepare(&self.published, input, nested).map_err(PreparationError::native)
        } else if matches!(tool, SHELL_TOOL | EXEC_COMMAND | SANDBOX_ACCESS_TOOL) {
            contained::prepare_session(
                &self.workspace.root,
                self.extensions.plugins.service_root(),
                tool,
                input,
                &self.workspace.credential_environment,
                &self.scope.session,
                lock(&self.approvals.permissions).msys_session_granted(&self.scope.session)
                    || self.approvals.policy.preset == grapt_permission::preset::Preset::Bypass,
            )
        } else {
            prepare_effect_with_plugins(
                &self.workspace.root,
                tool,
                input,
                &self.published,
                &self.extensions.plugins,
                self.extensions.plugin_generation.as_deref(),
                &self.workspace.credential_environment,
            )
        }
    }

    async fn prepare_lsp(
        &self,
        input: &BoundedToolInput,
    ) -> Result<PreparedEffect, PreparationError> {
        let root = self.workspace.root.clone();
        let service = self.extensions.plugins.service_root().to_path_buf();
        let credentials = self.workspace.credential_environment.clone();
        let input = input.clone();
        tokio::task::spawn_blocking(move || {
            diagnostics::navigation::prepare(&root, &service, &credentials, &input)
        })
        .await
        .map_err(PreparationError::native)?
        .map_err(PreparationError::native)
    }

    async fn preparation_failure(
        &self,
        tool: &str,
        hook_replaced_input: bool,
        error: PreparationError,
    ) -> ToolTerminalOutcome {
        if matches!(&error, PreparationError::PlanMode) {
            return self
                .early_failure(tool, ToolFailureReason::PlanMode, error.to_string())
                .await;
        }
        let error = error.to_string();
        if hook_replaced_input {
            return self.rejected_hook_input(tool, &error).await;
        }
        let detail = if sandbox::receipt(&error).is_some() {
            error
        } else {
            format!("tool preparation failed: {error}")
        };
        self.early_failure(tool, ToolFailureReason::EffectFailed, detail)
            .await
    }

    async fn authorize_with_hooks(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
        mut options: ToolRunOptions,
        prepared: PreparedEffect,
    ) -> ToolTerminalOutcome {
        let _edit = if let EffectTarget::Edit(path) = &prepared.target {
            match self.edits.enter(path).await {
                Ok(permit) => Some(permit),
                Err(error) => {
                    return self
                        .early_failure(
                            &tool,
                            ToolFailureReason::AuthorityUnavailable,
                            error.to_string(),
                        )
                        .await;
                }
            }
        } else {
            None
        };
        let mut plan = match self.permission_plan(&prepared, &input, options.hook.permission) {
            Ok(plan) => plan,
            Err(error) => return self.early_failure(&tool, error.reason, error.detail).await,
        };
        if let Some(hooks) = &self.hooks {
            let decision = async {
                if !self
                    .needs_permission_hook(&plan, &prepared)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    return Ok(crate::hooks::HookResult::default());
                }
                let value = serde_json::from_slice(input.as_bytes())
                    .map_err(|_| "permission hook input is invalid JSON")?;
                let alias = self
                    .published
                    .routes
                    .get(&tool)
                    .map(|route| format!("mcp__{}__{}", route.server, route.tool.as_str()));
                hooks
                    .fire_tool(
                        crate::hooks::Event::PermissionRequest,
                        &self.scope.session,
                        (&tool, &call),
                        &value,
                        alias.as_deref(),
                    )
                    .await
                    .map_err(|error| error.to_string())
            }
            .await;
            match decision {
                Ok(output) => {
                    hook_decision::layers(&mut plan.layers, &plan.checks, output.permission);
                    sandbox_access::consent_layers(&mut plan.layers, &plan.checks);
                    options.hook.notes.extend(output.notes);
                }
                Err(reason) => {
                    return self
                        .early_failure(
                            &tool,
                            ToolFailureReason::EffectFailed,
                            format!("PermissionRequest hook refused; no effect ran: {reason}"),
                        )
                        .await
                }
            }
        }
        self.authorize_prepared(
            PreparedCall {
                attempt,
                call,
                tool,
                input,
            },
            options,
            prepared,
            plan,
        )
        .await
    }
}
