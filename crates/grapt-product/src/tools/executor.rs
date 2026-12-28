use super::*;
use crate::hooks::Event;
use grapt_engine::continuation::tool_policies::{ResultNotes, CORRECTIONS, HOOKS};

mod file_targets;
mod formatted;
mod targets;

impl GovernedToolExecutor<FilesystemArtifactStore> for ProjectToolExecutor {
    fn execute(
        &self,
        _capability: CapabilityId,
        call: ToolCallId,
        input: BoundedToolInput,
        _progress: BoundedProgressSink,
        cancellation: ToolCancellation,
        artifacts: BoundedArtifactWriter<FilesystemArtifactStore>,
    ) -> BoxFuture<'static, ToolExecutionTerminal> {
        // Dispatch consumes the prepared effect, including its native pins.
        // The executor must not retain another copy through post-effect hooks.
        let Some((target, language_servers)) = lock(&self.target).take() else {
            return Box::pin(async move { already_dispatched(&artifacts) });
        };
        let owner = self.question_owner();
        let private = self.private.clone();
        let dispatch = Dispatch::snapshot(self);
        Box::pin(dispatch.run(
            owner,
            target,
            CallInput {
                call,
                input,
                cancellation,
                artifacts,
                language_servers,
                private,
            },
        ))
    }
}

/// A repeated dispatch of one prepared effect runs nothing again.
fn already_dispatched(
    artifacts: &BoundedArtifactWriter<FilesystemArtifactStore>,
) -> ToolExecutionTerminal {
    match artifacts.capture(std::io::Cursor::new(
        b"Prepared effect was already dispatched; no effect ran again".to_vec(),
    )) {
        Ok(detail) => {
            ToolExecutionTerminal::failed(ToolFailureReason::AuthorityUnavailable, Some(detail))
        }
        Err(error) => ToolExecutionTerminal::capture_failed(error),
    }
}

/// The governed call one dispatch runs: its id, prepared input, cancellation
/// and output writer.
struct CallInput {
    call: ToolCallId,
    input: BoundedToolInput,
    cancellation: ToolCancellation,
    artifacts: BoundedArtifactWriter<FilesystemArtifactStore>,
    /// Whether an edit's diagnostics may start a language server.
    language_servers: diagnostics::Consent,
    /// The paths this call was authorized around.
    private: Option<Arc<sandbox::PrivatePaths>>,
}

/// What the process owner reports while an effect runs: the sandbox receipt
/// that seals its output, and a terminal input delivery that stays
/// unacknowledged until its output is captured.
struct EffectRecords {
    receipt: Option<sandbox::Receipt>,
    delivery: Option<terminal::Delivery>,
    /// True when the executed effect produced an immutable `secode-image-v1`
    /// receipt (either `view_image` or multimodal `read`), requiring untouched
    /// output bytes across hooks/plugins and secret-bearing keyed capture.
    image_receipt: bool,
    /// True when the shell command goes on without this call: the output is a
    /// structured handle, not the command's text.
    running: bool,
}

/// The executor state one dispatch owns for the lifetime of its future.
struct Dispatch {
    workspace: runtime_context::ToolWorkspace,
    extensions: runtime_context::ToolExtensions,
    store: runtime_context::ToolStore,
    scope: runtime_context::CallScope,
    forms: grapt_extensions::mcp::elicitation::FormProducer<crate::mcp_events::HubEvents>,
    child: crate::application::tool_seam::ChildSeam,
    tool: String,
    vocabulary: grapt_engine::tool_lens::LensVocabulary,
    attempt: Option<grapt_types::PhysicalAttemptId>,
    machine_output: bool,
    typed_input: bool,
    hooks: Option<Arc<crate::hooks::HookRuntime>>,
    corrections: Vec<String>,
    pre_annotations: Vec<String>,
    refusal_hint: Option<String>,
    observation: Option<Arc<shadow::Dispatch>>,
}

impl Dispatch {
    fn snapshot(executor: &ProjectToolExecutor) -> Self {
        Self {
            workspace: executor.workspace.clone(),
            extensions: executor.extensions.clone(),
            store: executor.store.clone(),
            scope: executor.scope.clone(),
            forms: executor.forms.clone(),
            child: executor.child_seam.clone(),
            tool: executor.tool.clone(),
            vocabulary: executor.vocabulary.clone(),
            attempt: executor.attempt.clone(),
            machine_output: executor.machine_output,
            typed_input: executor.typed_input,
            hooks: executor.hooks.as_ref().map(Arc::clone),
            corrections: executor.corrections.clone(),
            pre_annotations: executor.pre_annotations.clone(),
            refusal_hint: executor.refusal_hint.clone(),
            observation: executor.observation.clone(),
        }
    }

    /// Run the effect, then its post-effect hooks, annotations and sandbox
    /// receipt, and capture what remains as the tool terminal.
    async fn run(
        mut self,
        owner: ask::Owner,
        target: EffectTarget,
        call: CallInput,
    ) -> ToolExecutionTerminal {
        if let Some(observation) = self.observation.take() {
            observation.started();
        }
        let preserve_output =
            self.machine_output || matches!(&target, EffectTarget::Image(_) | EffectTarget::Lsp(_));
        let sensitive_output = target_output_is_sensitive(&target, self.machine_output);
        let mut records = EffectRecords {
            receipt: match &target {
                EffectTarget::TerminalExec(spec) => Some(spec.environment.pending_receipt()),
                EffectTarget::Shell { environment, .. } => Some(environment.pending_receipt()),
                _ => None,
            },
            delivery: None,
            image_receipt: matches!(&target, EffectTarget::Image(_)),
            running: false,
        };
        let hook_alias = match &target {
            EffectTarget::Mcp { route, .. } => {
                Some(format!("mcp__{}__{}", route.server, route.tool.as_str()))
            }
            _ => None,
        };
        // PreToolUse has already run before preparation and authorization.
        let mut annotations = std::mem::take(&mut self.pre_annotations);
        let result = self.effect(target, owner, &call, &mut records).await;
        let preserve_output = preserve_output || records.image_receipt;
        let sensitive_output = sensitive_output || records.image_receipt;
        if matches!(
            self.tool.as_str(),
            EXEC_COMMAND | WRITE_STDIN | SANDBOX_ACCESS_TOOL
        ) {
            let raw = match &result {
                Ok(output) => std::str::from_utf8(output).ok(),
                Err(failure) => Some(failure.detail.as_str()),
            };
            if let Some(receipt) = raw.and_then(sandbox::Receipt::parse) {
                records.receipt = Some(receipt);
            }
        }
        self.post_tool_use(&call, hook_alias.as_deref(), &mut annotations)
            .await;
        let result = match self.extensions.generation_hooking("hook.execute.after") {
            Some(generation) => {
                self.plugin_after_hook(
                    generation,
                    &call,
                    result,
                    &mut annotations,
                    records.image_receipt,
                )
                .await
            }
            None => result,
        };
        let result = annotate_result(result, &CORRECTIONS, &self.corrections, preserve_output);
        let result = annotate_result(result, &HOOKS, &annotations, preserve_output);
        // Enforcement belongs to the process owner, outside plugin result edits.
        let result = match records.receipt {
            Some(receipt) => result
                .and_then(|output| {
                    receipt
                        .output(
                            output,
                            self.tool == SHELL_TOOL && !records.running,
                            self.machine_output,
                            grapt_runtime::TOOL_ARTIFACT_MAX_BYTES,
                        )
                        .map_err(|error| {
                            mcp_call::EffectFailure::from_source(
                                ToolFailureReason::EffectFailed,
                                error,
                            )
                        })
                })
                .map_err(|mut failure| {
                    failure.detail = receipt.error(&failure.detail);
                    failure
                }),
            None => result,
        };
        // In place, so a finished effect never loses its terminal to an
        // interrupt that lands while its output is hashed and stored.
        crate::application::read_projection::blocking(|| {
            self.capture(result, records.delivery, &call.artifacts, sensitive_output)
        })
    }

    /// Fire PostToolUse after dispatch; its notes, or why it failed, join the
    /// annotations.
    async fn post_tool_use(
        &self,
        call: &CallInput,
        hook_alias: Option<&str>,
        annotations: &mut Vec<String>,
    ) {
        let Some(runtime) = self.hooks.as_deref() else {
            return;
        };
        let output = match serde_json::from_slice::<serde_json::Value>(call.input.as_bytes()) {
            Ok(value) => runtime
                .fire_tool(
                    Event::PostToolUse,
                    &self.scope.session,
                    (&self.tool, &call.call),
                    &value,
                    hook_alias,
                )
                .await
                .map_err(|error| error.to_string()),
            Err(_) => Err("prepared tool input could not be decoded".into()),
        };
        match output {
            Ok(output) => annotations.extend(output.notes),
            Err(reason) => annotations.push(format!(
                "PostToolUse hook failed after dispatch; the effect already ran \
                     (do not retry solely for this hook failure): {reason}"
            )),
        }
    }

    /// Let plugin `hook.execute.after` callbacks rewrite the effect's result or
    /// failure detail.
    async fn plugin_after_hook(
        &self,
        generation: &grapt_plugin::PluginGeneration,
        call: &CallInput,
        result: Result<Vec<u8>, mcp_call::EffectFailure>,
        annotations: &mut Vec<String>,
        immutable_image_receipt: bool,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let input_value = serde_json::from_slice::<serde_json::Value>(call.input.as_bytes())
            .unwrap_or(serde_json::Value::Null);
        match result {
            Ok(output) => {
                self.after_success(
                    generation,
                    &call.call,
                    input_value,
                    output,
                    annotations,
                    immutable_image_receipt,
                )
                .await
            }
            Err(failure) => {
                self.after_failure(generation, &call.call, input_value, failure)
                    .await
            }
        }
    }

    async fn after_success(
        &self,
        generation: &grapt_plugin::PluginGeneration,
        call: &ToolCallId,
        input_value: serde_json::Value,
        output: Vec<u8>,
        annotations: &mut Vec<String>,
        immutable_image_receipt: bool,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let encoded = serde_json::from_slice::<serde_json::Value>(&output).ok();
        let result_value = encoded
            .clone()
            .unwrap_or_else(|| serde_json::json!({"output":String::from_utf8_lossy(&output)}));
        let event = serde_json::json!({
            "tool": self.tool,
            "sessionID": self.scope.session.as_str(),
            "agent": self.scope.agent.as_str(),
            "messageID": self.scope.message.as_str(),
            "callID": call.as_str(),
            "input": input_value,
            "status": "completed",
            "result": result_value,
        });
        let event = match self.apply_after_callbacks(generation, call, event).await {
            Ok(Some(event)) => event,
            Ok(None) => return Ok(output),
            Err(error) => {
                annotations.push(after_hook_failure(&error));
                return Ok(output);
            }
        };
        finalize_after_result(
            &self.tool,
            encoded,
            output,
            &event,
            immutable_image_receipt,
            annotations,
        )
    }

    async fn after_failure(
        &self,
        generation: &grapt_plugin::PluginGeneration,
        call: &ToolCallId,
        input_value: serde_json::Value,
        mut failure: mcp_call::EffectFailure,
    ) -> Result<Vec<u8>, mcp_call::EffectFailure> {
        let event = serde_json::json!({
            "tool": self.tool,
            "sessionID": self.scope.session.as_str(),
            "agent": self.scope.agent.as_str(),
            "messageID": self.scope.message.as_str(),
            "callID": call.as_str(),
            "input": input_value,
            "status": "error",
            "error": {"message":failure.detail},
        });
        match self.apply_after_callbacks(generation, call, event).await {
            Ok(Some(event)) if failure.reason != ToolFailureReason::EffectUnknown => {
                if let Some(detail) = event
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(serde_json::Value::as_str)
                {
                    failure.detail = detail.to_owned();
                }
                Err(failure)
            }
            Ok(Some(_) | None) => Err(failure),
            Err(error) => {
                failure.detail.push('\n');
                failure.detail.push_str(&after_hook_failure(&error));
                Err(failure)
            }
        }
    }

    async fn apply_after_callbacks(
        &self,
        generation: &grapt_plugin::PluginGeneration,
        call: &ToolCallId,
        event: serde_json::Value,
    ) -> Result<Option<serde_json::Value>, crate::plugin_runtime::PluginRuntimeError> {
        self.extensions
            .plugins
            .apply_callbacks(
                (generation, "tool", "hook.execute.after"),
                event,
                self.scope.hook_authority(call),
                crate::plugin_runtime::OnCallbackFailure::Skip,
            )
            .await
    }

    /// Capture the settled result as the tool terminal's artifact. A terminal
    /// input delivery is acknowledged only once its output is captured.
    fn capture(
        &self,
        result: Result<Vec<u8>, mcp_call::EffectFailure>,
        delivery: Option<terminal::Delivery>,
        artifacts: &BoundedArtifactWriter<FilesystemArtifactStore>,
        sensitive_output: bool,
    ) -> ToolExecutionTerminal {
        match result {
            Ok(output) => match if sensitive_output {
                artifacts.capture_sensitive(std::io::Cursor::new(output))
            } else {
                artifacts.capture(std::io::Cursor::new(output))
            } {
                Ok(output) => {
                    if let Some(delivery) = delivery {
                        delivery.captured();
                    }
                    ToolExecutionTerminal::completed(Some(output))
                }
                Err(error) => ToolExecutionTerminal::capture_failed(error),
            },
            Err(mut failure) => {
                // Edit diagnostics are canonical in the artifact. Each replay
                // renders the anchor in its own active vocabulary.
                if self.tool != EDIT_TOOL {
                    failure.detail = native_failure::format_for_lens(
                        &self.tool,
                        false,
                        &failure.detail,
                        &self.workspace.credential_environment,
                        &self.vocabulary,
                    );
                }
                match if sensitive_output {
                    artifacts.capture_sensitive(std::io::Cursor::new(failure.detail.into_bytes()))
                } else {
                    artifacts.capture(std::io::Cursor::new(failure.detail.into_bytes()))
                } {
                    Ok(detail) => ToolExecutionTerminal::failed(failure.reason, Some(detail)),
                    Err(error) => {
                        let capture_failure = ToolExecutionTerminal::capture_failed(error);
                        if failure.reason == ToolFailureReason::EffectUnknown {
                            ToolExecutionTerminal::failed(failure.reason, None)
                        } else {
                            capture_failure
                        }
                    }
                }
            }
        }
    }
}

fn finalize_after_result(
    tool: &str,
    encoded: Option<serde_json::Value>,
    output: Vec<u8>,
    event: &serde_json::Value,
    immutable_image_receipt: bool,
    annotations: &mut Vec<String>,
) -> Result<Vec<u8>, mcp_call::EffectFailure> {
    if immutable_image_receipt {
        return Ok(output);
    }
    let Some(value) = event.get("result") else {
        return Ok(output);
    };
    // A plugin may edit rendered terminal text. The registry still owns
    // the operation identity, cursor, status and other receipt fields.
    let terminal = matches!(tool, EXEC_COMMAND | WRITE_STDIN);
    let receipt;
    let value = if terminal {
        let Some(mut original) = encoded else {
            return Ok(output);
        };
        let Some(text) = value.get("output").and_then(serde_json::Value::as_str) else {
            return Ok(output);
        };
        let Some(field) = original.get_mut("output") else {
            return Ok(output);
        };
        *field = serde_json::Value::String(text.to_owned());
        receipt = original;
        &receipt
    } else {
        if let (None, Some(text)) = (
            encoded,
            value.get("output").and_then(serde_json::Value::as_str),
        ) {
            if tool == READ_TOOL && image::has_receipt(text) {
                return Ok(output);
            }
            return Ok(text.as_bytes().to_vec());
        }
        value
    };
    match serde_json::to_vec(value) {
        Ok(bytes) if !terminal || bytes.len() as u64 <= grapt_runtime::TOOL_ARTIFACT_MAX_BYTES => {
            if tool == READ_TOOL && std::str::from_utf8(&bytes).is_ok_and(image::has_receipt) {
                return Ok(output);
            }
            Ok(bytes)
        }
        Ok(_) => Ok(output),
        Err(error) => {
            annotations.push(after_hook_failure(&error.to_string()));
            Ok(output)
        }
    }
}

fn after_hook_failure(error: &dyn std::fmt::Display) -> String {
    format!("Plugin tool after hook failed after dispatch: {error}")
}

fn target_output_is_sensitive(target: &EffectTarget, machine_output: bool) -> bool {
    machine_output
        || matches!(
            target,
            EffectTarget::CodeMode { .. }
                | EffectTarget::IntegrationCommand { .. }
                | EffectTarget::WebFetch(_)
                | EffectTarget::Image(_)
                | EffectTarget::Mcp { .. }
        )
}

#[cfg(test)]
pub(crate) fn annotate_success_output(
    output: Vec<u8>,
    annotations: &[String],
    preserve_output: bool,
) -> Result<Vec<u8>, String> {
    annotate_result(Ok(output), &HOOKS, annotations, preserve_output)
        .map_err(|failure| failure.detail)
}

#[cfg(test)]
pub(crate) fn annotate_failure_detail(detail: String, annotations: &[String]) -> String {
    match annotate_result(
        Err(mcp_call::EffectFailure::from(detail)),
        &HOOKS,
        annotations,
        false,
    ) {
        Err(failure) => failure.detail,
        Ok(_) => String::new(),
    }
}

/// Model-facing outputs can carry corrections and hook context. Machine consumers must receive
/// exactly the effect's bytes: in particular, do not add keys to CodeMode's
/// nested JSON envelope or append text to plugin credential/interpolation data.
/// Image receipts also have a strict schema and byte-prefix recognition.
fn annotate_result(
    result: Result<Vec<u8>, mcp_call::EffectFailure>,
    notes: &ResultNotes,
    annotations: &[String],
    preserve_output: bool,
) -> Result<Vec<u8>, mcp_call::EffectFailure> {
    if annotations.is_empty() {
        return result;
    }
    match result {
        Ok(output) if preserve_output => Ok(output),
        Ok(mut output) => {
            let max_bytes =
                usize::try_from(grapt_runtime::TOOL_ARTIFACT_MAX_BYTES).unwrap_or(usize::MAX);
            if let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&output) {
                match value.as_object_mut() {
                    Some(object) if !object.contains_key(notes.key) => {
                        object.insert(notes.key.into(), serde_json::json!(annotations));
                    }
                    _ => {
                        value = serde_json::json!({
                            "output": value,
                            notes.key: annotations,
                        });
                    }
                }
                let serialized = value.to_string().into_bytes();
                if serialized.len() <= max_bytes {
                    return Ok(serialized);
                }
            }
            append_annotations(&mut output, notes, annotations);
            Ok(output)
        }
        Err(mut failure) => {
            let mut detail = failure.detail.into_bytes();
            append_annotations(&mut detail, notes, annotations);
            failure.detail = String::from_utf8_lossy(&detail).into_owned();
            Err(failure)
        }
    }
}

fn append_annotations(output: &mut Vec<u8>, notes: &ResultNotes, annotations: &[String]) {
    output.extend_from_slice(notes.heading.as_bytes());
    output.extend_from_slice(serde_json::json!(annotations).to_string().as_bytes());
}

/// Cancels one plugin call if its future is dropped before it settles, so an
/// interrupted or abandoned tool call cannot keep running in the bridge.
struct PluginCallGuard {
    plugins: Arc<crate::plugin_runtime::PluginRuntime>,
    generation: grapt_plugin::PluginGenerationId,
    plugin: String,
    call: String,
    armed: bool,
}

impl Drop for PluginCallGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let plugins = Arc::clone(&self.plugins);
        let (generation, plugin, call) = (
            self.generation,
            std::mem::take(&mut self.plugin),
            std::mem::take(&mut self.call),
        );
        handle.spawn(async move {
            let _ = plugins.cancel_call(generation, plugin, call).await;
        });
    }
}

async fn run_plugin_tool(
    plugins: &Arc<crate::plugin_runtime::PluginRuntime>,
    route: grapt_plugin::PluginToolRoute,
    arguments: serde_json::Value,
    scope: &super::runtime_context::CallScope,
    call: &ToolCallId,
) -> Result<Vec<u8>, mcp_call::EffectFailure> {
    let mut guard = PluginCallGuard {
        plugins: Arc::clone(plugins),
        generation: route.generation,
        plugin: route.plugin_id.clone(),
        call: call.as_str().to_owned(),
        armed: true,
    };
    let invocation = plugins.invoke(
        route,
        arguments,
        scope.plugin_context_json(call),
        scope.plugin_scope(),
        call.as_str().to_owned(),
    );
    // An interrupt drops this future mid-await and the guard then cancels the
    // bridge call. No product owner signals `ToolCancellation`, so the guard is
    // the cancellation path.
    let result = invocation.await;
    guard.armed = false;
    result.map_err(mcp_call::EffectFailure::from)
}

#[cfg(test)]
mod lifecycle_output_tests {
    use super::*;
    use crate::tmp_guard::Dir;

    #[test]
    fn lifecycle_annotations_preserve_json_values_and_existing_keys() -> Result<(), String> {
        let annotations = vec!["policy context".to_owned()];
        for value in [
            serde_json::json!({"sum": 7}),
            serde_json::json!([1, 2]),
            serde_json::json!(null),
            serde_json::json!({"hookAnnotations": ["original"], "sum": 7}),
        ] {
            let encoded = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
            let output = annotate_result(Ok(encoded), &HOOKS, &annotations, false)
                .map_err(|failure| failure.detail)?;
            let annotated: serde_json::Value =
                serde_json::from_slice(&output).map_err(|error| error.to_string())?;
            assert_eq!(annotated["hookAnnotations"], serde_json::json!(annotations));
            if value.is_object() && value.get("hookAnnotations").is_none() {
                assert_eq!(annotated["sum"], value["sum"]);
            } else {
                assert_eq!(annotated["output"], value);
            }
        }
        Ok(())
    }

    #[test]
    fn lifecycle_machine_outputs_are_byte_exact() -> Result<(), String> {
        for original in [
            br#"{ "value": {"sum":7}, "artifacts": [] }"#.to_vec(),
            br#"{"kind":"secode-image-v1","data":"pixels"}"#.to_vec(),
            b"secret credential\n".to_vec(),
            vec![0, 255, 1],
        ] {
            let output = annotate_result(
                Ok(original.clone()),
                &HOOKS,
                &["policy context".to_owned()],
                true,
            )
            .map_err(|failure| failure.detail)?;
            assert_eq!(output, original);
        }
        Ok(())
    }

    #[test]
    fn lifecycle_failure_annotations_preserve_uncertainty_and_original_detail() {
        let failure = mcp_call::EffectFailure::new(
            ToolFailureReason::EffectUnknown,
            "dispatch result unknown".to_owned(),
        );
        let Err(failure) = annotate_result(
            Err(failure),
            &HOOKS,
            &["PostToolUse hook failed after dispatch".to_owned()],
            true,
        ) else {
            panic!("an uncertain effect became successful");
        };
        assert_eq!(failure.reason, ToolFailureReason::EffectUnknown);
        assert!(failure.detail.starts_with("dispatch result unknown\n"));
        assert!(failure
            .detail
            .contains("PostToolUse hook failed after dispatch"));
    }

    #[test]
    fn settlement_annotations_keep_the_plugin_error_source() {
        use std::error::Error as _;

        let error = grapt_plugin::PluginError::Invocation("fixture refused".into());
        let runtime = crate::plugin_runtime::PluginRuntimeError::from(error);
        let Err(failure) = annotate_result(
            Err(mcp_call::EffectFailure::from(runtime)),
            &HOOKS,
            &["policy context".into()],
            false,
        ) else {
            panic!("a plugin failure became successful");
        };
        assert_eq!(failure.reason, ToolFailureReason::EffectFailed);
        assert_eq!(
            failure.detail,
            "plugin invocation failed: fixture refused\n\n[Lifecycle hook annotations]\n[\"policy context\"]"
        );
        let source = failure.source().and_then(std::error::Error::source);
        assert!(matches!(
            source.and_then(|source| source.downcast_ref::<grapt_plugin::PluginError>()),
            Some(grapt_plugin::PluginError::Invocation(message)) if message == "fixture refused"
        ));
    }

    #[test]
    fn inline_mcp_outputs_use_secret_bearing_keyed_capture_and_fit_with_hook_notes(
    ) -> Result<(), String> {
        use grapt_store::artifact::{ArtifactKind, ArtifactStore, CaptureBound, Sensitivity};

        let route = grapt_extensions::mcp::McpRoute {
            server: "demo".to_owned(),
            tool: grapt_mcp::McpToolName::new("search").ok_or("tool name")?,
            description: Some("demo search".to_owned()),
            output_schema: None,
            launch: grapt_extensions::mcp::LaunchIdentity {
                program: "demo-mcp".to_owned(),
                cwd: ".".to_owned(),
                arguments: Vec::new(),
                incarnation: 1,
                declaration: Arc::new(grapt_extensions::mcp::Declaration::Disabled),
            },
        };
        let target = EffectTarget::Mcp {
            route,
            arguments: serde_json::json!({}),
        };
        assert!(
            target_output_is_sensitive(&target, false),
            "inline MCP outputs must route through secret-bearing keyed capture"
        );

        let payload_str = format!("MCP_HEAD_{}_MCP_TAIL", "m".repeat(1_048_046));
        assert_eq!(payload_str.len(), 1_048_064);
        let hook_note = "h".repeat(1024);
        let annotated = annotate_result(
            Ok(payload_str.as_bytes().to_vec()),
            &HOOKS,
            std::slice::from_ref(&hook_note),
            false,
        )
        .map_err(|failure| failure.detail)?;
        assert!(annotated.len() <= grapt_runtime::TOOL_ARTIFACT_MAX_BYTES as usize);
        let text = std::str::from_utf8(&annotated).map_err(|error| error.to_string())?;
        assert!(
            text.starts_with(&payload_str),
            "accepted MCP payload bytes must be preserved intact"
        );
        assert!(text.contains(&hook_note));

        let root =
            std::env::temp_dir().join(format!("grapt-executor-mcp-keyed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = FilesystemArtifactStore::open(
            &root,
            b"executor-mcp-keyed-secret".to_vec(),
            Box::new(grapt_store::SystemClock),
        )
        .map_err(|error| error.to_string())?;
        let bound = CaptureBound::new(grapt_runtime::TOOL_ARTIFACT_MAX_BYTES, 64 * 1024)
            .ok_or("capture bound")?;
        let secret_cap = store
            .capture(
                std::io::Cursor::new(&annotated),
                bound,
                ArtifactKind::CapturedOutput,
                Sensitivity::SecretBearing,
            )
            .map_err(|error| error.to_string())?;
        let ordinary_cap = store
            .capture(
                std::io::Cursor::new(&annotated),
                bound,
                ArtifactKind::CapturedOutput,
                Sensitivity::Ordinary,
            )
            .map_err(|error| error.to_string())?;
        assert!(secret_cap.disposition().is_complete());
        assert_ne!(
            secret_cap.reference().digest(),
            ordinary_cap.reference().digest(),
            "secret-bearing keyed capture must differ from unkeyed ordinary addressing"
        );
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn multimodal_read_image_receipt_survives_hooks_after_plugins_and_keyed_capture(
    ) -> Result<(), String> {
        use grapt_store::artifact::{ArtifactKind, ArtifactStore, CaptureBound, Sensitivity};

        let root = Dir::new("executor-read-image").map_err(|e| e.to_string())?;
        let canonical = std::fs::canonicalize(&root).map_err(|e| e.to_string())?;
        let img = ::image::RgbaImage::from_pixel(4, 3, ::image::Rgba([10, 20, 30, 255]));
        let img_path = canonical.join("shot.png");
        img.save(&img_path).map_err(|e| e.to_string())?;
        let raw =
            BoundedToolInput::new(br#"{"path":"shot.png"}"#.to_vec()).map_err(|e| e.to_string())?;
        let documents::ReadOutput::Image(receipt) =
            documents::run_read_typed(&canonical, &img_path, &raw).map_err(|e| e.to_string())?
        else {
            return Err("expected ReadOutput::Image".into());
        };
        let encoded: serde_json::Value =
            serde_json::from_slice(&receipt).map_err(|e| e.to_string())?;
        let identity_event = serde_json::json!({"result": encoded.clone()});
        let mut notes = Vec::new();
        // Without immutability, serde_json re-serializes with sorted keys (`{"data":...`),
        // breaking the `{"kind":"secode-image-` receipt prefix.
        let broken = finalize_after_result(
            READ_TOOL,
            Some(encoded.clone()),
            receipt.clone(),
            &identity_event,
            false,
            &mut notes,
        )
        .map_err(|f| f.detail)?;
        assert!(!image::has_receipt(
            std::str::from_utf8(&broken).map_err(|e| e.to_string())?
        ));
        // With `immutable_image_receipt = true` and `preserve_output = true`, both
        // identity `hook.execute.after` callbacks and hook notes preserve exact bytes.
        let after = finalize_after_result(
            READ_TOOL,
            Some(encoded),
            receipt.clone(),
            &identity_event,
            true,
            &mut notes,
        )
        .map_err(|f| f.detail)?;
        let annotated =
            annotate_result(Ok(after), &HOOKS, &["PreToolUse policy note".into()], true)
                .map_err(|f| f.detail)?;
        assert_eq!(annotated, receipt);
        let text = std::str::from_utf8(&annotated).map_err(|e| e.to_string())?;
        assert!(image::has_receipt(text));
        assert!(image::replay(text).is_ok());

        let store = FilesystemArtifactStore::open(
            canonical.join("artifacts"),
            b"read-image-keyed-secret".to_vec(),
            Box::new(grapt_store::SystemClock),
        )
        .map_err(|e| e.to_string())?;
        let bound = CaptureBound::new(grapt_runtime::TOOL_ARTIFACT_MAX_BYTES, 64 * 1024)
            .ok_or("capture bound")?;
        let keyed = store
            .capture(
                std::io::Cursor::new(&annotated),
                bound,
                ArtifactKind::CapturedOutput,
                Sensitivity::SecretBearing,
            )
            .map_err(|e| e.to_string())?;
        let plain = store
            .capture(
                std::io::Cursor::new(&annotated),
                bound,
                ArtifactKind::CapturedOutput,
                Sensitivity::Ordinary,
            )
            .map_err(|e| e.to_string())?;
        assert_ne!(keyed.reference().digest(), plain.reference().digest());
        // A plugin after-callback on a plain-text `read` cannot forge an image receipt.
        let forged = serde_json::json!({"result": {"output": text}});
        let kept = finalize_after_result(
            READ_TOOL,
            None,
            b"1: hello\n".to_vec(),
            &forged,
            false,
            &mut notes,
        )
        .map_err(|f| f.detail)?;
        assert_eq!(kept, b"1: hello\n");
        Ok(())
    }
}
