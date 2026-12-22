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
        let vocabulary = self.vocabulary_for_call(options.canonical_vocabulary);
        if let Some((reason, detail)) = early_builtin_policy_refusal(
            &self.approvals.policy,
            &vocabulary,
            &tool,
            options.observation.as_deref(),
        ) {
            return self.early_failure(&tool, reason, detail).await;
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

/// Policy and closed-vocabulary gate run before schema decoding so excluded,
/// withheld, or unadvertised built-in tools never leak serde field lists or
/// bypass closed-lens telemetry on hook-modified calls.
fn early_builtin_policy_refusal(
    policy: &crate::permission_preset::ResolvedPolicy,
    vocabulary: &grapt_engine::tool_lens::LensVocabulary,
    tool: &str,
    observation: Option<&crate::tools::shadow::Dispatch>,
) -> Option<(ToolFailureReason, String)> {
    if !policy.permits_agent_tool(tool) {
        return Some((
            ToolFailureReason::AuthorityUnavailable,
            "tool is excluded by this agent or an ancestor's tool list".to_owned(),
        ));
    }
    if crate::tools::catalog::BUILTIN_TOOL_NAMES.contains(&tool) && !vocabulary.allows_builtin(tool)
    {
        if let Some(observation) = observation {
            observation.hinted(grapt_engine::call_repair::Hint::UnknownTool);
        }
        return Some((
            ToolFailureReason::EffectFailed,
            "requested tool is not available in this tool surface".to_owned(),
        ));
    }
    if crate::tools::catalog::BUILTIN_TOOL_NAMES.contains(&tool) {
        if let Some(detail) = policy.withholding_refusal(tool) {
            return Some((ToolFailureReason::AuthorityUnavailable, detail));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn withheld_builtins_preserve_authority_refusal_plan_git_and_closed_lens_telemetry(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let ids = grapt_store::OsRandomIds::seed().map_err(|e| e.to_string())?;
        let ledger = Arc::new(crate::tools::shadow::Ledger::open(dir.path(), &ids));
        let session: grapt_types::SessionId = "ses_prepare_policy_test".parse()?;
        let obs = ledger
            .dispatch(
                &session,
                None,
                crate::tools::shadow::Origin::Direct,
                "write",
            )
            .ok_or("shadow observation")?;

        let open_vocab = grapt_engine::tool_lens::LensVocabulary::canonical();
        let inspect = crate::permission_preset::ResolvedPolicy::for_test(
            grapt_permission::preset::Preset::Inspect,
            grapt_types::SessionMode::Implement,
            grapt_permission::preset::ShellContainment::Contained,
        );
        let (reason, detail) = early_builtin_policy_refusal(&inspect, &open_vocab, "edit", None)
            .ok_or("withheld edit must fail before decoding")?;
        assert_eq!(reason, ToolFailureReason::AuthorityUnavailable);
        assert!(
            detail.contains("fs.modify is denied by this Session's inspect permission preset")
                && !detail.contains("old_text"),
            "got: {detail}"
        );
        assert!(early_builtin_policy_refusal(&inspect, &open_vocab, "read", None).is_none());

        // Preset::Author names the author preset on shell; Plan mode lets read-only git through.
        let author = crate::permission_preset::ResolvedPolicy::for_test(
            grapt_permission::preset::Preset::Author,
            grapt_types::SessionMode::Implement,
            grapt_permission::preset::ShellContainment::Contained,
        );
        let (_, shell_detail) =
            early_builtin_policy_refusal(&author, &open_vocab, SHELL_TOOL, None)
                .ok_or("author must withhold shell")?;
        assert!(
            shell_detail.contains("shell is denied by this Session's author permission preset"),
            "got: {shell_detail}"
        );
        let author_plan = crate::permission_preset::ResolvedPolicy::for_test(
            grapt_permission::preset::Preset::Author,
            grapt_types::SessionMode::Plan,
            grapt_permission::preset::ShellContainment::Contained,
        );
        assert!(
            early_builtin_policy_refusal(&author_plan, &open_vocab, SHELL_TOOL, None).is_none()
        );

        // Configured read:deny on view_image emits `read is denied by ...` for image_failure.rs.
        let read_denied = crate::permission_preset::ResolvedPolicy::for_test_with_documents(
            grapt_permission::preset::Preset::Maintainer,
            grapt_types::SessionMode::Implement,
            &[grapt_extensions::CatalogDocument {
                source: "grapt.jsonc".into(),
                directory: dir.path().to_path_buf(),
                origin: grapt_plugin::PluginOrigin::UserGlobal,
                value: grapt_config::decode(
                    br#"{"permission":{"read":"deny"}}"#,
                    grapt_extensions::bounds()?,
                )?
                .into_value(),
            }],
        )?;
        let (_, img_detail) =
            early_builtin_policy_refusal(&read_denied, &open_vocab, "view_image", None)
                .ok_or("read:deny must withhold view_image")?;
        assert!(
            img_detail.starts_with("read is denied by "),
            "got: {img_detail}"
        );

        let closed = grapt_engine::tool_lens::LensVocabulary::from_pairs([("read", "Read")])?
            .with_closed(true);
        let (closed_reason, closed_detail) =
            early_builtin_policy_refusal(&inspect, &closed, "write", Some(&obs))
                .ok_or("unadvertised write on closed lens must fail")?;
        assert_eq!(closed_reason, ToolFailureReason::EffectFailed);
        assert!(closed_detail.contains("not available") && !closed_detail.contains("`write`"));
        assert_eq!(
            ledger.lens_diagnostic_count(
                grapt_types::tool_lens::LensDiagnosticKind::UnadvertisedRefused
            ),
            1
        );

        // CodeMode nested calls and outside-turn calls use canonical vocabulary
        // (open), so a closed openai@1 lens never refuses canonical `edit`/`shell`.
        let maintainer = crate::permission_preset::ResolvedPolicy::for_test(
            grapt_permission::preset::Preset::Maintainer,
            grapt_types::SessionMode::Implement,
            grapt_permission::preset::ShellContainment::Contained,
        );
        let openai_closed = grapt_engine::tool_lens::LensVocabulary::from_pairs([
            ("read", "read"),
            ("apply_patch", "apply_patch"),
            ("exec_command", "exec_command"),
        ])?
        .with_closed(true);
        assert!(early_builtin_policy_refusal(&maintainer, &openai_closed, "edit", None).is_some());
        assert!(
            early_builtin_policy_refusal(&maintainer, &openai_closed, SHELL_TOOL, None).is_some()
        );
        assert!(early_builtin_policy_refusal(&maintainer, &open_vocab, "edit", None).is_none());
        assert!(early_builtin_policy_refusal(&maintainer, &open_vocab, SHELL_TOOL, None).is_none());
        Ok(())
    }
}
