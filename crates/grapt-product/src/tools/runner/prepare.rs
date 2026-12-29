//! Tool policy screening, effect preparation, and PermissionRequest hooks.

use std::sync::Arc;

use grapt_runtime::BoundedToolInput;
use grapt_types::{ToolCallId, ToolFailureReason, ToolTerminalOutcome};

use super::authorize::PreparedCall;
use crate::tools::{
    codemode, contained, diagnostics, ephemeral, hook_decision, lock, memory, plan_mode,
    prepare_effect_with_plugins, private_access::PrivateAccess, sandbox, sandbox_access, schema,
    EffectTarget, PermissionToolRunner, PreparationError, PreparedEffect, ToolRunOptions,
    BUILTIN_TOOL_NAMES, EXECUTE_TOOL, EXEC_COMMAND, SANDBOX_ACCESS_TOOL, SHELL_TOOL, WRITE_STDIN,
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
        let refuse =
            |reason, detail| self.early_failure_for_lens(&tool, reason, detail, &vocabulary);
        if let Some((reason, detail)) = early_builtin_policy_refusal(
            &self.approvals.policy,
            &vocabulary,
            &tool,
            options.observation.as_deref(),
        ) {
            return refuse(reason, detail).await;
        }
        if self.workspace.ephemeral {
            if let Err(detail) = ephemeral::ensure_supported(&tool) {
                return refuse(ToolFailureReason::EffectFailed, detail.to_string()).await;
            }
        }
        // Every published MCP or plugin tool keeps its original schema on
        // ordinary model calls as well as CodeMode/machine-output calls.
        if let Err(error) = schema::validate_published(&self.published, &tool, input.as_bytes()) {
            if options.hook.input.is_some() {
                return self.rejected_hook_input(&tool, error).await;
            }
            return refuse(
                ToolFailureReason::EffectFailed,
                format!("tool input does not match its published schema: {error}"),
            )
            .await;
        }
        let preparation = self
            .prepare_tool_effect(&tool, &input, nested, options.create_only)
            .await;
        let (mut prepared, private) = match preparation {
            Ok(prepared) => prepared,
            Err(error) => {
                return self
                    .preparation_failure(&tool, options.hook.input.is_some(), error, &vocabulary)
                    .await;
            }
        };
        if self.approvals.policy.denies_memory_write() && prepared.action == "memory.write" {
            return refuse(
                ToolFailureReason::AuthorityUnavailable,
                "memory.write is denied by the agent permission policy; do not repeat the call"
                    .to_owned(),
            )
            .await;
        }
        if let EffectTarget::TerminalExec(spec) = &mut prepared.target {
            if let Err(error) = self.workspace.terminals.prepare_grants(&self.project, spec) {
                return refuse(ToolFailureReason::AuthorityUnavailable, error.to_string()).await;
            }
        }
        let call = PreparedCall {
            attempt,
            call,
            tool,
            input,
            private: private.paths.clone(),
        };
        self.authorize_with_hooks(call, options, prepared, &private)
            .await
    }

    /// Called under the edit queue permit, after a miss. Preview the same
    /// resolved file with all read policy layers, without running any hooks.
    pub(in crate::tools) async fn may_show_edit_lines(
        &self,
        expected: &std::path::Path,
        path: &str,
    ) -> bool {
        let read = crate::tools::READ_TOOL;
        let vocabulary = self.vocabulary_for_call(false);
        if !self.permits_hint_candidate(read)
            || !vocabulary.allows_builtin(read)
            || self
                .extensions
                .plugin_generation
                .as_ref()
                .is_some_and(|generation| {
                    crate::plugin_runtime::PluginRuntime::registrations_gate_tool_read(
                        generation.registrations(),
                    )
                })
            || self.hooks.as_ref().is_some_and(|hooks| {
                hooks.gates_tool_read()
                    || [
                        crate::hooks::Event::PreToolUse,
                        crate::hooks::Event::PermissionRequest,
                    ]
                    .into_iter()
                    .any(|event| hooks.matches_tool(event, read, Some(vocabulary.name_for(read))))
            })
        {
            return false;
        }
        let Ok(input) =
            BoundedToolInput::new(serde_json::json!({"path": path}).to_string().into_bytes())
        else {
            return false;
        };
        let Ok((prepared, private)) = self.prepare_tool_effect(read, &input, None, false).await
        else {
            return false;
        };
        if !matches!(&prepared.target, EffectTarget::Read(target) if target == expected) {
            return false;
        }
        let Ok(plan) = self.permission_plan(
            &prepared,
            &private,
            &input,
            crate::hooks::PermissionDecision::Default,
            false,
        ) else {
            return false;
        };
        matches!(
            self.preview_effect(&plan, &prepared).await,
            Ok(grapt_permission::PermissionCreateEffect::Allow)
        )
    }

    async fn prepare_tool_effect(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        nested: Option<grapt_runtime::NestedTools>,
        create_only: bool,
    ) -> Result<(PreparedEffect, PrivateAccess), PreparationError> {
        let access = if BUILTIN_TOOL_NAMES.contains(&tool) {
            self.screen_private(tool, input).await?
        } else {
            PrivateAccess::default()
        };
        let effect = if create_only && tool == crate::tools::WRITE_TOOL {
            let (root, input) = (self.workspace.root.clone(), input.clone());
            tokio::task::spawn_blocking(move || {
                crate::tools::coding::prepare_create(&root, &input)
                    .map_err(PreparationError::native)
            })
            .await
            .map_err(PreparationError::native)?
        } else {
            self.prepare_screened_effect(tool, input, nested).await
        };
        match effect {
            Ok(prepared) => {
                let access = self.settle_private(access, &prepared.target).await?;
                Ok((prepared, access))
            }
            Err(error) => Err(access.conceal(self.approvals.policy.preset, error)),
        }
    }

    async fn prepare_screened_effect(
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
            self.prepare_session_shell(tool, input, ephemeral::prepare)
                .await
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
            self.prepare_session_shell(tool, input, contained::prepare_session)
                .await
        } else if BUILTIN_TOOL_NAMES.contains(&tool) {
            self.prepare_builtin(tool, input).await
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

    /// Resolves, reads and hashes the files a built-in names, so it stays off
    /// the async workers. Nothing has run yet, so an interrupt may drop it.
    async fn prepare_builtin(
        &self,
        tool: &str,
        input: &BoundedToolInput,
    ) -> Result<PreparedEffect, PreparationError> {
        let (root, tool, input) = (self.workspace.root.clone(), tool.to_owned(), input.clone());
        let (published, plugins) = (self.published.clone(), Arc::clone(&self.extensions.plugins));
        let generation = self.extensions.plugin_generation.clone();
        let credentials = self.workspace.credential_environment.clone();
        tokio::task::spawn_blocking(move || {
            prepare_effect_with_plugins(
                &root,
                &tool,
                &input,
                &published,
                &plugins,
                generation.as_deref(),
                &credentials,
            )
        })
        .await
        .map_err(PreparationError::native)?
    }

    /// Reads sandbox policy and the program about to run, so it stays off the
    /// async workers.
    async fn prepare_session_shell(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        prepare: contained::PrepareSession,
    ) -> Result<PreparedEffect, PreparationError> {
        let root = self.workspace.root.clone();
        let service = self.extensions.plugins.service_root().to_path_buf();
        let credentials = self.workspace.credential_environment.clone();
        let (tool, input, session) = (tool.to_owned(), input.clone(), self.scope.session.clone());
        let granted = lock(&self.approvals.permissions).msys_session_granted(&session)
            || self.approvals.policy.preset == grapt_permission::preset::Preset::Bypass;
        tokio::task::spawn_blocking(move || {
            prepare(
                &root,
                &service,
                &tool,
                &input,
                &credentials,
                &session,
                granted,
            )
        })
        .await
        .map_err(PreparationError::native)?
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
        vocabulary: &grapt_engine::tool_lens::LensVocabulary,
    ) -> ToolTerminalOutcome {
        if matches!(&error, PreparationError::PlanMode) {
            return self
                .early_failure_for_lens(
                    tool,
                    ToolFailureReason::PlanMode,
                    error.to_string(),
                    vocabulary,
                )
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
        self.early_failure_for_lens(tool, ToolFailureReason::EffectFailed, detail, vocabulary)
            .await
    }

    async fn authorize_with_hooks(
        &self,
        invocation: PreparedCall,
        mut options: ToolRunOptions,
        prepared: PreparedEffect,
        private: &PrivateAccess,
    ) -> ToolTerminalOutcome {
        let PreparedCall {
            call, tool, input, ..
        } = &invocation;
        let _edit = if let EffectTarget::Edit(path) = &prepared.target {
            match self.edits.enter(path).await {
                Ok(permit) => Some(permit),
                Err(error) => {
                    return self
                        .early_failure(
                            tool,
                            ToolFailureReason::AuthorityUnavailable,
                            error.to_string(),
                        )
                        .await;
                }
            }
        } else {
            None
        };
        let mut plan = match self.permission_plan(
            &prepared,
            private,
            input,
            options.hook.permission,
            options.typed_input,
        ) {
            Ok(plan) => plan,
            Err(error) => return self.early_failure(tool, error.reason, error.detail).await,
        };
        if let Some(hooks) = &self.hooks {
            let event = crate::hooks::Event::PermissionRequest;
            let alias = self
                .published
                .routes
                .get(tool)
                .map(|route| format!("mcp__{}__{}", route.server, route.tool.as_str()));
            let decision = async {
                // The preview only schedules matching hooks. `begin` repeats
                // its rejection lookup and evaluation, and fails closed.
                if !hooks.matches_tool(event, tool, alias.as_deref())
                    || !self
                        .needs_permission_hook(&plan, &prepared)
                        .await
                        .map_err(|error| error.to_string())?
                {
                    return Ok(crate::hooks::HookResult::default());
                }
                let value = serde_json::from_slice(input.as_bytes())
                    .map_err(|_| "permission hook input is invalid JSON")?;
                hooks
                    .fire_tool(
                        event,
                        &self.scope.session,
                        (tool, call),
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
                            tool,
                            ToolFailureReason::EffectFailed,
                            format!("PermissionRequest hook refused; no effect ran: {reason}"),
                        )
                        .await
                }
            }
        }
        self.authorize_prepared(invocation, options, prepared, plan)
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

    #[test]
    fn anthropic_direct_dispatch_canonicalizes_decodes_and_blocks_unadvertised_or_ambiguous(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::tools::runner::dispatch::{
            canonicalize_direct_tool, is_unadvertised_closed_builtin,
        };
        use crate::tools::{catalog, prepare_effect};
        use grapt_engine::tool_lens::WireDecodeResult;
        use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};

        let scratch = tempfile::tempdir()?;
        std::fs::write(scratch.path().join("a.rs"), "fn main() {}\n")?;
        let anth = crate::tools::selection::compile_builtin_lens_for_pin(
            LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh),
            grapt_provider::ProtocolFamily::AnthropicMessages,
            false,
            None,
        )?;
        let vocab = anth.vocabulary();
        let no_routes = std::collections::BTreeMap::new();

        // All 8 renamed tools canonicalize, decode wire args, and pass prepare_effect!
        for (wire, expected_canonical, raw_json) in [
            ("Read", "read", r#"{"file_path":"a.rs"}"#),
            (
                "Edit",
                "edit",
                r#"{"file_path":"a.rs","old_string":"main","new_string":"run"}"#,
            ),
            ("Write", "write", r#"{"file_path":"b.rs","content":"hi"}"#),
            ("Glob", "glob", r#"{"pattern":"*.rs"}"#),
            ("Grep", "grep", r#"{"pattern":"main"}"#),
            ("Bash", "shell", r#"{"command":"echo ok","timeout":300000}"#),
            (
                "Agent",
                "subagent",
                r#"{"prompt":"inspect","subagent_type":"explorer"}"#,
            ),
            ("WebFetch", "web_fetch", r#"{"url":"https://example.com"}"#),
        ] {
            assert!(
                !is_unadvertised_closed_builtin(false, vocab, wire),
                "{wire}"
            );
            let canonical = canonicalize_direct_tool(false, vocab, wire.to_owned());
            assert_eq!(canonical, expected_canonical);
            if matches!(canonical.as_str(), "read" | "glob" | "grep" | "shell") {
                assert!(plan_mode::allows_tool(&canonical), "{wire} -> {canonical}");
            }
            if canonical != "subagent" {
                assert!(ephemeral::ensure_supported(&canonical).is_ok(), "{wire}");
            }
            let input = BoundedToolInput::new(raw_json.as_bytes().to_vec())?;
            let decoded = match vocab.decode_wire_input_checked(&canonical, input) {
                WireDecodeResult::Decoded(v) | WireDecodeResult::Unchanged(v) => v,
                other => return Err(format!("unexpected decode for {wire}: {other:?}").into()),
            };
            let prepared = prepare_effect(scratch.path(), &canonical, &decoded, &no_routes)?;
            assert!(!prepared.action.is_empty());
        }

        // Unadvertised lowercase canonical names are blocked on direct calls, NEVER on nested calls.
        for unadv in [
            "edit",
            "read",
            "shell",
            "subagent",
            "apply_patch",
            "exec_command",
        ] {
            assert!(
                is_unadvertised_closed_builtin(false, vocab, unadv),
                "{unadv}"
            );
            assert!(
                !is_unadvertised_closed_builtin(true, vocab, unadv),
                "{unadv}"
            );
        }

        // Ambiguous colliding wire + canonical keys are flagged without partial mutation.
        let ambig = BoundedToolInput::new(
            br#"{"file_path":"a.rs","path":"b.rs","old_string":"x","new_string":"y"}"#.to_vec(),
        )?;
        assert!(matches!(
            vocab.decode_wire_input_checked("edit", ambig.clone()),
            WireDecodeResult::Ambiguous(_)
        ));
        let (_, repair) = catalog::repair_schemas().repair("edit", ambig);
        assert!(
            repair.is_none(),
            "call_repair must not partially rewrite ambiguous alias+declared"
        );

        Ok(())
    }

    #[test]
    fn anthropic_native_failures_name_wire_tools_and_omit_dropped_exec(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::tools::{EDIT_TOOL, READ_TOOL};
        use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};

        let anth = crate::tools::selection::compile_builtin_lens_for_pin(
            LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh),
            grapt_provider::ProtocolFamily::AnthropicMessages,
            false,
            None,
        )?;
        let vocab = anth.vocabulary();
        // Lens-aware native failures name Bash/old_string and never suggest dropped exec_command.
        let bash_err = crate::tools::native_failure::format_for_lens(
            SHELL_TOOL,
            false,
            "shell exited with status 1",
            &[],
            vocab,
        );
        assert!(
            bash_err.starts_with("shell failed (exit)") && !bash_err.contains("exec_command"),
            "{bash_err}"
        );
        // Round-trip through public_detail validator for BOTH Read and Bash failures.
        assert!(
            crate::tools::native_failure::public_detail(SHELL_TOOL, None, true, &bash_err)
                .is_some(),
            "Bash failure failed public_detail validation: {bash_err}"
        );
        let read_err = crate::tools::native_failure::format_for_lens(
            READ_TOOL,
            false,
            "file not found: a.rs",
            &[],
            vocab,
        );
        assert!(
            crate::tools::native_failure::public_detail(READ_TOOL, None, true, &read_err).is_some(),
            "Read failure failed public_detail validation: {read_err}"
        );
        let edit_err = crate::tools::native_failure::format_for_lens(
            EDIT_TOOL,
            false,
            "edit old_text not found in a.rs",
            &[],
            vocab,
        );
        assert!(edit_err.contains("Edit old_string not found"), "{edit_err}");
        // Agent nullable subagent_type (`null` and `"explorer"`), approval resource, and invalid role rejection.
        let scratch = tempfile::tempdir()?;
        let no_routes = std::collections::BTreeMap::new();
        let decode_agent = |raw: &[u8]| -> Result<BoundedToolInput, Box<dyn std::error::Error>> {
            match vocab.decode_wire_input_checked(
                crate::tools::SUBAGENT_TOOL,
                BoundedToolInput::new(raw.to_vec())?,
            ) {
                grapt_engine::tool_lens::WireDecodeResult::Decoded(v)
                | grapt_engine::tool_lens::WireDecodeResult::Unchanged(v) => Ok(v),
                other => Err(format!("unexpected decode: {other:?}").into()),
            }
        };
        let null_role = decode_agent(br#"{"prompt":"check","subagent_type":null}"#)?;
        let prep_null = crate::tools::prepare_effect(
            scratch.path(),
            crate::tools::SUBAGENT_TOOL,
            &null_role,
            &no_routes,
        )?;
        assert_eq!(prep_null.resource, "check");
        let named_role = decode_agent(br#"{"prompt":"check","subagent_type":"explorer"}"#)?;
        let prep_named = crate::tools::prepare_effect(
            scratch.path(),
            crate::tools::SUBAGENT_TOOL,
            &named_role,
            &no_routes,
        )?;
        assert_eq!(prep_named.resource, "explorer: check");
        let bad_role = decode_agent(br#"{"prompt":"check","subagent_type":"Bad Role!"}"#)?;
        assert!(crate::tools::prepare_effect(
            scratch.path(),
            crate::tools::SUBAGENT_TOOL,
            &bad_role,
            &no_routes,
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn anthropic_agent_screening_allows_subagent_type_while_canonical_rejects_it(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use grapt_engine::tool_lens::{LensVocabulary, WireDecodeResult};
        use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};
        let sub = crate::tools::SUBAGENT_TOOL;
        let anth = crate::tools::selection::compile_builtin_lens_for_pin(
            LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh),
            grapt_provider::ProtocolFamily::AnthropicMessages,
            false,
            None,
        )?;
        let vocab = anth.vocabulary();
        let schemas = crate::tools::catalog::repair_schemas();
        let decode = |raw: &[u8]| -> Result<BoundedToolInput, Box<dyn std::error::Error>> {
            match vocab.decode_wire_input_checked(sub, BoundedToolInput::new(raw.to_vec())?) {
                WireDecodeResult::Decoded(v) | WireDecodeResult::Unchanged(v) => Ok(v),
                other => Err(format!("unexpected decode: {other:?}").into()),
            }
        };
        for valid in [
            br#"{"prompt":"inspect","subagent_type":"explorer"}"#.as_slice(),
            br#"{"prompt":"inspect","subagent_type":null}"#.as_slice(),
            br#"{"prompt":"inspect"}"#.as_slice(),
        ] {
            let decoded = decode(valid)?;
            assert!(schemas
                .screen_with_policy(sub, &decoded, vocab, || true, |_| true)
                .is_none());
        }
        let bogus = decode(br#"{"prompt":"inspect","bogus":1}"#)?;
        let ref_anth = schemas
            .screen_with_policy(sub, &bogus, vocab, || true, |_| true)
            .ok_or("bogus")?;
        assert!(
            ref_anth
                .detail
                .contains("Agent takes: prompt, subagent_type"),
            "{}",
            ref_anth.detail
        );
        let can_in =
            BoundedToolInput::new(br#"{"task":"inspect","agent_type":"explorer"}"#.to_vec())?;
        let ref_can = schemas
            .screen_with_policy(
                sub,
                &can_in,
                &LensVocabulary::canonical(),
                || true,
                |_| true,
            )
            .ok_or("canonical must reject agent_type")?;
        assert!(
            ref_can.detail.ends_with("subagent takes: task"),
            "{}",
            ref_can.detail
        );
        Ok(())
    }

    #[test]
    fn google_direct_dispatch_canonicalizes_wire_tools_and_blocks_unadvertised(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::tools::{
            prepare_effect,
            runner::dispatch::{canonicalize_direct_tool, is_unadvertised_closed_builtin},
        };
        use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};
        let scratch = tempfile::tempdir()?;
        std::fs::write(
            scratch.path().join("a.rs"),
            "fn main() {}
",
        )?;
        let google = crate::tools::selection::compile_builtin_lens_for_pin(
            LensPin::new(LensId::Google, LensVersion::V1, HostShell::PosixSh),
            grapt_provider::ProtocolFamily::GoogleGemini,
            false,
            None,
        )?;
        let (vocab, no_routes) = (google.vocabulary(), std::collections::BTreeMap::new());
        for (wire, expected, raw) in [
            ("read_file", "read", r#"{"file_path":"a.rs"}"#),
            (
                "replace",
                "edit",
                r#"{"file_path":"a.rs","old_string":"main","new_string":"run"}"#,
            ),
            (
                "write_file",
                "write",
                r#"{"file_path":"b.rs","content":"hi"}"#,
            ),
            ("grep_search", "grep", r#"{"pattern":"main"}"#),
            ("list_directory", "list", r#"{"path":"."}"#),
            (
                "run_shell_command",
                "shell",
                r#"{"command":"echo ok","timeout_ms":300000}"#,
            ),
        ] {
            assert!(!is_unadvertised_closed_builtin(false, vocab, wire));
            let canonical = canonicalize_direct_tool(false, vocab, wire.to_owned());
            assert_eq!(canonical, expected);
            let decoded = match vocab.decode_wire_input_checked(
                &canonical,
                BoundedToolInput::new(raw.as_bytes().to_vec())?,
            ) {
                grapt_engine::tool_lens::WireDecodeResult::Decoded(v)
                | grapt_engine::tool_lens::WireDecodeResult::Unchanged(v) => v,
                other => return Err(format!("{wire}: {other:?}").into()),
            };
            assert!(
                !prepare_effect(scratch.path(), &canonical, &decoded, &no_routes)?
                    .action
                    .is_empty()
            );
        }
        for unadv in [
            "read",
            "edit",
            "write",
            "grep",
            "list",
            "shell",
            "patch",
            "exec_command",
            "subagent",
        ] {
            assert!(
                is_unadvertised_closed_builtin(false, vocab, unadv)
                    && !is_unadvertised_closed_builtin(true, vocab, unadv)
            );
        }
        let empty =
            grapt_runtime::BoundedToolInput::new(b"{}".to_vec()).map_err(|e| e.to_string())?;
        let r = crate::tools::catalog::repair_schemas()
            .screen_with_policy("edit", &empty, vocab, || false, |_| true)
            .ok_or("hint")?;
        assert!(r.detail.contains("`replace`"), "{}", r.detail);
        Ok(())
    }
}
