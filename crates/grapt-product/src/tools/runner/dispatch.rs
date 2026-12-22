//! Turn and outside-turn tool dispatch entrypoints and plugin input callbacks.

use std::sync::Arc;

use grapt_runtime::{BoundedToolInput, BoxFuture, ToolCancellation};
use grapt_types::{ToolCallId, ToolFailureReason, ToolTerminalOutcome};

use crate::tools::{
    catalog, ephemeral, plan_mode, shadow, PermissionToolRunner, ToolRunOptions,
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
                machine_output: options.machine_output,
                canonical_vocabulary: true,
                plugin_hooks: options.plugin_hooks,
                hook: crate::hooks::HookResult::default(),
                observation: observation.clone(),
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

    pub(in crate::tools) fn run_for_output(
        &self,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        call: ToolCallId,
        tool: String,
        input: BoundedToolInput,
        origin: shadow::Origin,
        nested: Option<grapt_runtime::NestedTools>,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        if self.planning() && !plan_mode::allows_tool(&tool) {
            return self.early_failure(
                &tool,
                ToolFailureReason::PlanMode,
                grapt_permission::session_mode::REFUSAL.into(),
            );
        }
        // Refuse before callbacks, preparation, permissions, or external work.
        // The integration-command effect runs only a plugin method's declared
        // argv through `run_plugin_host_effect`; no model or CodeMode call can
        // name it.
        if tool == INTEGRATION_COMMAND_TOOL {
            return self.early_failure(
                &tool,
                ToolFailureReason::EffectFailed,
                "plugin_integration_command is a product-internal effect, not a tool; no command ran"
                    .into(),
            );
        }
        if self.workspace.ephemeral {
            if let Err(detail) = ephemeral::ensure_supported(&tool) {
                return self.early_failure(
                    &tool,
                    ToolFailureReason::EffectFailed,
                    detail.to_string(),
                );
            }
        }
        let runner = self.clone();
        Box::pin(async move {
            let observation =
                runner
                    .shadow
                    .dispatch(&runner.scope.session, attempt.as_ref(), origin, &tool);
            let nested_call = matches!(origin, shadow::Origin::Nested);
            if let Some(refused) =
                runner.repeated_key(&tool, &input, nested_call, observation.as_deref())
            {
                return finished(observation, refused.await);
            }
            // Before hooks, preparation and permissions: every later check
            // sees the repaired call.
            let (input, repair) = catalog::repair_schemas().repair(&tool, input);
            if let (Some(repair), Some(observation)) = (repair, &observation) {
                observation.repaired(repair);
            }
            let outcome = runner
                .apply_input_callbacks(
                    attempt,
                    call,
                    tool,
                    input,
                    ToolRunOptions {
                        machine_output: nested_call,
                        canonical_vocabulary: nested_call,
                        plugin_hooks: true,
                        hook: crate::hooks::HookResult::default(),
                        observation: observation.clone(),
                        cancellation: None,
                        typed_input: false,
                    },
                    nested,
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
            let input = match runner.extensions.plugin_generation.as_deref() {
                Some(generation) => {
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
