//! Turn and outside-turn tool dispatch entrypoints and plugin input callbacks.

use std::sync::Arc;

use grapt_engine::call_repair::Repair;
use grapt_runtime::{BoundedToolInput, BoxFuture, ToolCancellation};
use grapt_types::{ToolCallId, ToolFailureReason, ToolTerminalOutcome};

use super::autocorrect::{self, Correcting};
use crate::tools::{
    background, catalog, ephemeral, plan_mode, shadow, PermissionToolRunner, ToolRunOptions,
    INTEGRATION_COMMAND_TOOL, SHELL_TOOL,
};

/// How a run outside any turn differs by who asked for it.
struct OutsideTurn {
    origin: shadow::Origin,
    machine_output: bool,
    /// Plugin `hook.execute.before` and `hook.execute.after` run together or not at all.
    plugin_hooks: bool,
    cancellation: Option<ToolCancellation>,
    /// Why an ephemeral Session refuses it.
    ephemeral: &'static str,
}

impl PermissionToolRunner {
    /// Run a host operation that originated inside a plugin callback.
    ///
    /// The outer callback already owns the plugin supervisor exchange, so
    /// attempting `hook.execute.before` again would wait on that same exchange
    /// until its timeout. The operation still enters the ordinary prepared
    /// permission and governed-effect path; only the reentrant plugin hook pass
    /// is omitted.
    pub(crate) fn run_plugin_host_effect(
        &self,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        self.run_outside_turn(
            call,
            tool,
            input,
            OutsideTurn {
                origin: shadow::Origin::PluginHost,
                machine_output: true,
                plugin_hooks: false,
                cancellation: None,
                ephemeral:
                    "plugin host effects are unavailable in ephemeral sessions; no effect ran",
            },
        )
    }

    /// Run a command a person typed into their Session, outside any turn.
    /// It takes the ordinary plugin-callback, prepared permission and
    /// governed-effect path, and its output reads as a model-facing shell
    /// result: any exit code completes, ending with that code. Firing
    /// `cancellation` stops the command; the run returns once its process
    /// group is reaped.
    pub(crate) fn run_user_shell(
        &self,
        call: ToolCallId,
        input: BoundedToolInput,
        cancellation: ToolCancellation,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        self.run_outside_turn(
            call,
            SHELL_TOOL.to_owned(),
            input,
            OutsideTurn {
                origin: shadow::Origin::User,
                machine_output: false,
                plugin_hooks: true,
                cancellation: Some(cancellation),
                ephemeral:
                    "direct shell commands are unavailable in ephemeral sessions; no command ran",
            },
        )
    }

    fn run_outside_turn(
        &self,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
        options: OutsideTurn,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        if self.planning() {
            return self.early_failure(
                &tool,
                ToolFailureReason::PlanMode,
                grapt_permission::session_mode::REFUSAL.into(),
            );
        }
        if self.workspace.ephemeral {
            return self.early_failure(
                &tool,
                ToolFailureReason::EffectFailed,
                options.ephemeral.into(),
            );
        }
        let runner = self.clone();
        Box::pin(async move {
            let observation =
                runner
                    .shadow
                    .dispatch(&runner.scope.session, None, options.origin, &tool);
            if let Some(refused) = runner.repeated_key(&tool, &input, true, observation.as_deref())
            {
                return finished(observation, refused.await);
            }
            let run = ToolRunOptions {
                create_only: false,
                machine_output: options.machine_output,
                canonical_vocabulary: true,
                plugin_hooks: options.plugin_hooks,
                hook: crate::hooks::HookResult::default(),
                observation: observation.clone(),
                corrections: Vec::new(),
                refusal_hint: None,
                cancellation: options.cancellation,
                typed_input: matches!(options.origin, shadow::Origin::User),
            };
            // The plugin input callback runs exactly when its after hook does.
            let outcome = if options.plugin_hooks {
                runner
                    .apply_input_callbacks(None, call, tool, input, run, None)
                    .await
            } else {
                runner
                    .run_prepared(None, call, tool, input, run, None)
                    .await
            };
            finished(observation, outcome)
        })
    }

    /// Check ownership before plugin input callbacks. Nested calls use
    /// canonical names but must respect the same request's external routes.
    fn dispatch_vocabulary(
        &self,
        tool: &str,
        nested: bool,
    ) -> Result<grapt_engine::tool_lens::LensVocabulary, BoxFuture<'static, ToolTerminalOutcome>>
    {
        let active = self.vocabulary_for_call(false);
        if active.external_unavailable(tool, nested) {
            return Err(self.early_failure_for_lens(
                tool,
                ToolFailureReason::AuthorityUnavailable,
                format!("Tool {tool} is unavailable for this request"),
                &active,
            ));
        }
        Ok(if nested {
            grapt_engine::tool_lens::LensVocabulary::canonical()
        } else {
            active
        })
    }

    /// The permitted tool a direct call's misspelled name can only have meant.
    /// It answers to the same ownership check as if the model had sent it.
    fn dispatch_intended(
        &self,
        tool: &str,
        nested: bool,
        vocabulary: &grapt_engine::tool_lens::LensVocabulary,
    ) -> Result<Option<String>, BoxFuture<'static, ToolTerminalOutcome>> {
        if nested {
            return Ok(None);
        }
        let intended = super::intended_tool(&self.published, vocabulary, tool)
            .filter(|name| self.permits_hint_candidate(name));
        if let Some(name) = &intended {
            self.dispatch_vocabulary(name, nested)?;
        }
        Ok(intended)
    }

    pub(in crate::tools) fn run_for_output(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
        origin: shadow::Origin,
        nested: Option<grapt_runtime::NestedTools>,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        let nested_call = matches!(origin, shadow::Origin::Nested);
        let vocabulary = match self.dispatch_vocabulary(&tool, nested_call) {
            Ok(vocabulary) => vocabulary,
            Err(refusal) => return refusal,
        };
        let intended = match self.dispatch_intended(&tool, nested_call, &vocabulary) {
            Ok(intended) => intended,
            Err(refusal) => return refusal,
        };
        let renamed = intended.is_some();
        let tool = match intended {
            Some(tool) => tool,
            None if is_unadvertised_closed_builtin(nested_call, &vocabulary, &tool) => {
                return self
                    .refuse_unadvertised_closed_builtin(attempt, tool, input, origin, vocabulary);
            }
            None => canonicalize_direct_tool(nested_call, &vocabulary, tool),
        };
        if let Some(refused) = self.refused_by_name(&tool, &vocabulary) {
            return refused;
        }
        let runner = self.clone();
        Box::pin(async move {
            let observation =
                runner
                    .shadow
                    .dispatch(&runner.scope.session, attempt.as_ref(), origin, &tool);
            if let (true, Some(observation)) = (renamed, &observation) {
                observation.repaired(Repair::Spelling);
            }
            let input = autocorrect::well_formed(input, observation.as_deref());
            if let Some(refused) =
                runner.repeated_key(&tool, &input, nested_call, observation.as_deref())
            {
                return finished(observation, refused.await);
            }
            // Before hooks, preparation and permissions: every later check
            // sees the call that runs.
            let corrected = runner
                .corrected(
                    &tool,
                    input,
                    renamed,
                    nested_call,
                    &vocabulary,
                    observation.as_deref(),
                )
                .await;
            let Correcting {
                input,
                create_only,
                notes,
                hint,
            } = match corrected {
                Ok(call) => call,
                Err(detail) => {
                    let outcome = runner
                        .early_failure_for_lens(
                            &tool,
                            ToolFailureReason::EffectFailed,
                            detail.into(),
                            &vocabulary,
                        )
                        .await;
                    return finished(observation, outcome);
                }
            };
            if runner.refuses_background(&tool, &input, nested_call).await {
                let outcome = runner
                    .early_failure_for_lens(
                        &tool,
                        ToolFailureReason::EffectFailed,
                        background::UNAVAILABLE.into(),
                        &vocabulary,
                    )
                    .await;
                return finished(observation, outcome);
            }
            let outcome = runner
                .apply_input_callbacks(
                    attempt,
                    call,
                    tool,
                    input,
                    ToolRunOptions {
                        create_only,
                        machine_output: nested_call,
                        canonical_vocabulary: nested_call,
                        plugin_hooks: true,
                        hook: crate::hooks::HookResult::default(),
                        observation: observation.clone(),
                        corrections: notes,
                        refusal_hint: hint,
                        cancellation: None,
                        typed_input: false,
                    },
                    nested,
                )
                .await;
            finished(observation, outcome)
        })
    }

    /// Refuse a tool this Session's mode never runs, whatever its arguments.
    fn refused_by_name(
        &self,
        tool: &str,
        vocabulary: &grapt_engine::tool_lens::LensVocabulary,
    ) -> Option<BoxFuture<'static, ToolTerminalOutcome>> {
        if self.planning() && !plan_mode::allows_tool(tool) {
            return Some(self.early_failure_for_lens(
                tool,
                ToolFailureReason::PlanMode,
                grapt_permission::session_mode::REFUSAL.into(),
                vocabulary,
            ));
        }
        // Refuse before callbacks, preparation, permissions, or external work.
        // The integration-command effect runs only a plugin method's declared
        // argv through `run_plugin_host_effect`; no model or CodeMode call can
        // name it.
        if tool == INTEGRATION_COMMAND_TOOL {
            return Some(self.early_failure_for_lens(
                tool,
                ToolFailureReason::EffectFailed,
                "plugin_integration_command is a product-internal effect, not a tool; no command ran"
                    .into(),
                vocabulary,
            ));
        }
        if self.workspace.ephemeral {
            if let Err(detail) = ephemeral::ensure_supported(tool) {
                return Some(self.early_failure_for_lens(
                    tool,
                    ToolFailureReason::EffectFailed,
                    detail.to_string(),
                    vocabulary,
                ));
            }
        }
        None
    }

    /// Whether the call asks for a background its caller does not have, which
    /// nobody is asked to approve.
    async fn refuses_background(
        &self,
        tool: &str,
        input: &BoundedToolInput,
        nested_call: bool,
    ) -> bool {
        let asks = tool == SHELL_TOOL
            && serde_json::from_slice::<serde_json::Value>(input.as_bytes())
                .is_ok_and(|input| input["run_in_background"] == true);
        asks && (nested_call
            || self.workspace.ephemeral
            || background::port(&self.child_seam, &self.scope.session)
                .await
                .is_none())
    }

    fn refuse_unadvertised_closed_builtin(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        tool: String,
        input: BoundedToolInput,
        origin: shadow::Origin,
        vocabulary: grapt_engine::tool_lens::LensVocabulary,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        let runner = self.clone();
        Box::pin(async move {
            let observation =
                runner
                    .shadow
                    .dispatch(&runner.scope.session, attempt.as_ref(), origin, &tool);
            if let Some(detail) = runner.approvals.policy.withholding_refusal(&tool) {
                let outcome = runner
                    .early_failure_for_lens(
                        &tool,
                        ToolFailureReason::AuthorityUnavailable,
                        detail,
                        &vocabulary,
                    )
                    .await;
                return finished(observation, outcome);
            }
            if let Some(refusal) = catalog::repair_schemas().screen_with_policy(
                &tool,
                &input,
                &vocabulary,
                || false,
                |canonical| runner.permits_hint_candidate(canonical),
            ) {
                let outcome = runner
                    .refuse(&tool, refusal, observation.as_deref(), &vocabulary)
                    .await;
                return finished(observation, outcome);
            }
            if let Some(obs) = observation.as_deref() {
                obs.hinted(grapt_engine::call_repair::Hint::UnknownTool);
            }
            let outcome = runner
                .early_failure_for_lens(
                    &tool,
                    ToolFailureReason::EffectFailed,
                    "requested tool is not available in this tool surface".into(),
                    &vocabulary,
                )
                .await;
            finished(observation, outcome)
        })
    }

    fn apply_input_callbacks(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
        options: ToolRunOptions,
        nested: Option<grapt_runtime::NestedTools>,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        let runner = self.clone();
        Box::pin(async move {
            let input_value = match serde_json::from_slice::<serde_json::Value>(input.as_bytes()) {
                Ok(value) => value,
                Err(error) => {
                    return runner
                        .early_failure(
                            &tool,
                            ToolFailureReason::EffectFailed,
                            format!("tool input is invalid JSON: {error}"),
                        )
                        .await;
                }
            };
            // The parse above refuses invalid JSON even when no plugin reads it.
            let input = match runner.extensions.generation_hooking("hook.execute.before") {
                Some(generation) => {
                    let typed = options.typed_input.then(|| input_value.clone());
                    let scope = runner.current_scope();
                    let event = serde_json::json!({
                        "tool": tool,
                        "sessionID": scope.session.as_str(),
                        "agent": scope.agent.as_str(),
                        "messageID": scope.message.as_str(),
                        "callID": call.as_str(),
                        "input": input_value,
                    });
                    match runner
                        .extensions
                        .plugins
                        .apply_callbacks(
                            (generation, "tool", "hook.execute.before"),
                            event,
                            scope.hook_authority(&call),
                            crate::plugin_runtime::OnCallbackFailure::Refuse,
                        )
                        .await
                    {
                        Ok(Some(event)) => {
                            let Some(value) = event.get("input") else {
                                return runner
                                    .early_failure(
                                        &tool,
                                        ToolFailureReason::EffectFailed,
                                        "plugin tool before hook removed the input".to_owned(),
                                    )
                                    .await;
                            };
                            if typed.as_ref().is_some_and(|typed| typed != value) {
                                return runner
                                    .early_failure(
                                        &tool,
                                        ToolFailureReason::EffectFailed,
                                        "a plugin before hook rewrote the typed command; it did not run".to_owned(),
                                    )
                                    .await;
                            }
                            let bytes = match serde_json::to_vec(value) {
                                Ok(bytes) => bytes,
                                Err(error) => {
                                    return runner.early_failure(&tool,
                                    ToolFailureReason::EffectFailed,
                                    format!("plugin tool before hook returned invalid input: {error}"),
                                )
                                .await;
                                }
                            };
                            match BoundedToolInput::new(bytes) {
                                Ok(input) => input,
                                Err(error) => {
                                    return runner.early_failure(&tool,
                                    ToolFailureReason::EffectFailed,
                                    format!("plugin tool before hook exceeded the input bound: {error}"),
                                )
                                .await;
                                }
                            }
                        }
                        Ok(None) => input,
                        Err(error) => {
                            return runner
                                .early_failure(
                                    &tool,
                                    ToolFailureReason::EffectFailed,
                                    format!("plugin tool before hook failed: {error}"),
                                )
                                .await;
                        }
                    }
                }
                None => input,
            };
            runner
                .run_prepared(attempt, call, tool, input, options, nested)
                .await
        })
    }
}

pub(super) fn is_unadvertised_closed_builtin(
    nested_call: bool,
    vocabulary: &grapt_engine::tool_lens::LensVocabulary,
    tool: &str,
) -> bool {
    !nested_call
        && vocabulary.is_closed()
        && !vocabulary.offers_wire(tool)
        && catalog::BUILTIN_TOOL_NAMES.contains(&tool)
}

pub(super) fn canonicalize_direct_tool(
    nested_call: bool,
    vocabulary: &grapt_engine::tool_lens::LensVocabulary,
    tool: String,
) -> String {
    if nested_call {
        tool
    } else {
        vocabulary
            .canonical_for(&tool)
            .map(str::to_owned)
            .unwrap_or(tool)
    }
}

/// A dispatch's outcome, after its shadow observation records it.
fn finished(
    observation: Option<Arc<shadow::Dispatch>>,
    outcome: ToolTerminalOutcome,
) -> ToolTerminalOutcome {
    if let Some(observation) = observation {
        observation.finish(&outcome);
    }
    outcome
}
