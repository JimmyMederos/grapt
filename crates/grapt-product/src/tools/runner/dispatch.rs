//! Turn and outside-turn tool dispatch entrypoints and plugin input callbacks.

use std::sync::Arc;

use grapt_runtime::{BoundedToolInput, BoxFuture, ToolCancellation};
use grapt_types::{ToolCallId, ToolFailureReason, ToolTerminalOutcome};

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
                read_rewritten: false,
                create_only: false,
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
        if is_unadvertised_closed_builtin(nested_call, &vocabulary, &tool) {
            return self
                .refuse_unadvertised_closed_builtin(attempt, tool, input, origin, vocabulary);
        }
        let tool = canonicalize_direct_tool(nested_call, &vocabulary, tool);
        if self.planning() && !plan_mode::allows_tool(&tool) {
            return self.early_failure_for_lens(
                &tool,
                ToolFailureReason::PlanMode,
                grapt_permission::session_mode::REFUSAL.into(),
                &vocabulary,
            );
        }
        // Refuse before callbacks, preparation, permissions, or external work.
        // The integration-command effect runs only a plugin method's declared
        // argv through `run_plugin_host_effect`; no model or CodeMode call can
        // name it.
        if tool == INTEGRATION_COMMAND_TOOL {
            return self.early_failure_for_lens(
                &tool,
                ToolFailureReason::EffectFailed,
                "plugin_integration_command is a product-internal effect, not a tool; no command ran"
                    .into(),
                &vocabulary,
            );
        }
        if self.workspace.ephemeral {
            if let Err(detail) = ephemeral::ensure_supported(&tool) {
                return self.early_failure_for_lens(
                    &tool,
                    ToolFailureReason::EffectFailed,
                    detail.to_string(),
                    &vocabulary,
                );
            }
        }
        let runner = self.clone();
        Box::pin(async move {
            let observation =
                runner
                    .shadow
                    .dispatch(&runner.scope.session, attempt.as_ref(), origin, &tool);
            let (input, create_only) = match runner.checked_input(
                &tool,
                input,
                nested_call,
                &vocabulary,
                observation.as_deref(),
            ) {
                Ok(decoded) => decoded,
                Err(refused) => return finished(observation, refused.await),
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
                        read_rewritten: false,
                        create_only,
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

    /// Before callbacks or permissions, repair direct builtin wire values,
    /// check repeated keys, interpret lens-specific coordinates, then apply
    /// canonical aliases. Count at most one repaired call in the ledger.
    fn checked_input(
        &self,
        tool: &str,
        input: BoundedToolInput,
        nested: bool,
        vocabulary: &grapt_engine::tool_lens::LensVocabulary,
        observation: Option<&shadow::Dispatch>,
    ) -> Result<(BoundedToolInput, bool), BoxFuture<'static, ToolTerminalOutcome>> {
        let (input, initial_repair) = repair_input(tool, input, nested, vocabulary);
        if let Some(refused) = self.repeated_key(tool, &input, nested, observation) {
            return Err(refused);
        }
        let (input, create_only, repair) = if !nested && catalog::BUILTIN_TOOL_NAMES.contains(&tool)
        {
            let (input, create_only) =
                decode_direct_input(vocabulary, tool, input).map_err(|detail| {
                    self.early_failure_for_lens(
                        tool,
                        ToolFailureReason::EffectFailed,
                        detail.into(),
                        vocabulary,
                    )
                })?;
            let (input, repair) = catalog::repair_schemas().repair(tool, input);
            (input, create_only, repair.or(initial_repair))
        } else {
            (input, false, initial_repair)
        };
        if let (Some(repair), Some(observation)) = (repair, observation) {
            observation.repaired(repair);
        }
        Ok((input, create_only))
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
        mut options: ToolRunOptions,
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
                            options.read_rewritten = matches!(tool.as_str(), "read" | "read_lines")
                                && value != &input_value;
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

/// Nested calls already speak canonical names. Only direct calls may
/// repair malformed wire JSON or whole decimals before lens decoding.
fn repair_input(
    tool: &str,
    input: BoundedToolInput,
    nested: bool,
    vocabulary: &grapt_engine::tool_lens::LensVocabulary,
) -> (BoundedToolInput, Option<grapt_engine::call_repair::Repair>) {
    let schemas = catalog::repair_schemas();
    if nested {
        schemas.repair(tool, input)
    } else {
        schemas.repair_wire(tool, input, vocabulary)
    }
}

pub(super) fn decode_direct_input(
    vocabulary: &grapt_engine::tool_lens::LensVocabulary,
    canonical_tool: &str,
    input: BoundedToolInput,
) -> Result<(BoundedToolInput, bool), &'static str> {
    match vocabulary.decode_wire_input_checked(canonical_tool, input) {
        grapt_engine::tool_lens::WireDecodeResult::Unchanged(decoded)
        | grapt_engine::tool_lens::WireDecodeResult::Decoded(decoded) => Ok((decoded, false)),
        grapt_engine::tool_lens::WireDecodeResult::CreateOnly(decoded) => Ok((decoded, true)),
        grapt_engine::tool_lens::WireDecodeResult::Invalid(reason) => Err(reason),
        grapt_engine::tool_lens::WireDecodeResult::Ambiguous(_) => Err(
            "tool input is invalid: conflicting alias and canonical parameters; pass only the advertised parameter name",
        ),
        grapt_engine::tool_lens::WireDecodeResult::BoundExceeded(_) => {
            Err("tool input exceeds the product size bound after decoding")
        }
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

#[test]
fn nested_read_keeps_canonical_repair_without_wire_recovery(
) -> Result<(), Box<dyn std::error::Error>> {
    let vocabulary = grapt_engine::tool_lens::LensVocabulary::canonical();
    let repair = |input: &str, nested| -> Result<_, Box<dyn std::error::Error>> {
        let input = BoundedToolInput::new(input.as_bytes().to_vec())?;
        Ok(repair_input("read", input, nested, &vocabulary).0)
    };
    let input = repair(r#"{"file_path":"a","limit":"20"}"#, true)?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(input.as_bytes())?,
        serde_json::json!({"path":"a","limit":20})
    );
    for raw in [
        r#"{"path":"a","limit":20,}"#,
        r#"{"path":"a","limit":20.0}"#,
    ] {
        assert_eq!(repair(raw, true)?.as_bytes(), raw.as_bytes());
        assert_ne!(repair(raw, false)?.as_bytes(), raw.as_bytes());
    }
    Ok(())
}
