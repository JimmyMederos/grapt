use super::*;
use crate::plugin_runtime::{CallbackCheckError, PluginRuntimeError};

pub(super) struct ContextHook {
    pub(super) plugins: Arc<crate::plugin_runtime::PluginRuntime>,
    pub(super) generation: Arc<grapt_plugin::PluginGeneration>,
    pub(super) session: grapt_types::SessionId,
    pub(super) agent: grapt_types::AgentId,
    pub(super) principal: grapt_api::SealedPrincipal,
}

const MAX_HOOK_ITEMS: usize = 512;

#[derive(Debug, thiserror::Error)]
pub(super) enum ContextHookError {
    #[error("tool {name} has invalid input schema: {source}")]
    ToolSchema {
        name: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("{0}")]
    Encode(#[from] serde_json::Error),
    #[error("{0}")]
    Callback(#[source] PluginRuntimeError),
    #[error("session context hook exceeds the {0}-byte bound")]
    ContextBound(usize),
    #[error("session context hook returned an invalid tool map")]
    ToolMap,
    #[error("session context hook returned an invalid description for {0}")]
    ToolDescription(String),
    #[error("session context hook returned an invalid system array")]
    SystemArray,
    #[error("session context hook returned an invalid messages array")]
    MessagesArray,
    #[error("session context hook cannot rewrite history containing typed tool or replay items")]
    StructuralRewrite,
    #[error("session context hook returned a non-text system part")]
    SystemPart,
    #[error("session context hook returned an invalid message role")]
    MessageRole,
    #[error("session context hook returned invalid message content")]
    MessageContent,
    #[error("session context hook returned a non-text message part")]
    MessagePart,
}

pub(super) fn apply_session_context_hook(
    hook: &ContextHook,
    model: &ResolvedModelTarget,
    input: &mut Vec<grapt_provider::CodexInputItem>,
    tools: &mut Vec<grapt_provider::ToolDefinition>,
    boundary: &mut RequestBoundary,
) -> Result<(), ContextHookError> {
    const MAX_HOOK_CONTEXT_BYTES: usize = 4 * 1024 * 1024;

    let (domain, name) = ("session", "hook.context");
    if !crate::plugin_runtime::PluginRuntime::has_callback(&hook.generation, domain, name) {
        return Ok(());
    }
    let (system, messages, structural) = project_context_input(input);
    let original_messages = serde_json::Value::Array(messages.clone());
    let value = serde_json::json!({
        "sessionID":hook.session.as_str(),
        "agent":hook.agent.as_str(),
        "model":{
            "providerID":model.provider().as_str(),
            "id":model.model().as_str(),
            "variant":model.model_ref().variant().map(grapt_types::ModelVariantId::as_str),
        },
        "system":system,
        "messages":messages,
        "tools":project_tools(tools)?,
    });
    let authority = grapt_plugin::CallAuthority::Scoped {
        scope: Arc::new(crate::plugin_runtime::PluginCallScope {
            principal: hook.principal.clone(),
            session: hook.session.clone(),
            agent: hook.agent.clone(),
            message: None,
            operations: crate::plugin_runtime::SESSION_CALL_OPERATIONS,
        }),
        call: format!("session-context:{}", hook.session.as_str()),
    };
    // A callback whose result cannot be applied is skipped like one that
    // failed: the chain keeps the context from before it.
    let project = |value: &serde_json::Value| {
        let encoded = serde_json::to_vec(value)?;
        if encoded.len() > MAX_HOOK_CONTEXT_BYTES {
            return Err(ContextHookError::ContextBound(MAX_HOOK_CONTEXT_BYTES));
        }
        let transformed = transformed_input(input, value, structural, &original_messages)?;
        Ok((transformed, updated_tools(tools, value)?))
    };
    let mut skipped = Vec::new();
    let applied = crate::application::read_projection::blocking(|| {
        hook.plugins.apply_checked_callbacks_blocking(
            (&hook.generation, domain, name),
            value,
            authority,
            (crate::plugin_runtime::OnCallbackFailure::Skip, &mut skipped),
            &|value| {
                project(value).map(drop).map_err(|error| match error {
                    ContextHookError::Encode(source) => CallbackCheckError::Json(source),
                    error => CallbackCheckError::Projection(error.to_string()),
                })
            },
        )
    })
    .map_err(ContextHookError::Callback)?;
    // A plugin whose context hook failed is skipped; the turn goes on and the
    // model is told which context it lacks, after any transformed input.
    let notices = skipped_notices(skipped, boundary);
    let Some(value) = applied else {
        input.extend(notices);
        return Ok(());
    };
    take_hooked(
        &value,
        (structural, &original_messages),
        input,
        tools,
        boundary,
    )?;
    input.extend(notices);
    Ok(())
}

/// Send what a hook made of the context [`project_context_input`] showed it.
fn take_hooked(
    value: &serde_json::Value,
    (structural, original_messages): (bool, &serde_json::Value),
    input: &mut Vec<grapt_provider::CodexInputItem>,
    tools: &mut Vec<grapt_provider::ToolDefinition>,
    boundary: &mut RequestBoundary,
) -> Result<(), ContextHookError> {
    let transformed = transformed_input(input, value, structural, original_messages)?;
    let updated_tools = updated_tools(tools, value)?;
    let old_prefix = system_prefix_len(input);
    // Each returned part is one prefix item. Counting roles instead would
    // take in an update that opens the history once the runtime item is gone.
    let new_prefix = value["system"].as_array().map_or(0, Vec::len);
    let messages_unchanged = value.get("messages") == Some(original_messages);
    let unchanged = unchanged_positions(input, &transformed, old_prefix, new_prefix);
    boundary.after_hook(old_prefix, new_prefix, structural, unchanged);
    boundary.turn_end = if messages_unchanged {
        new_prefix + boundary.turn_end.saturating_sub(old_prefix)
    } else {
        transformed.len()
    };
    *input = transformed;
    *tools = updated_tools;
    Ok(())
}

/// What a plugin's context hook does to the system parts and tools it is shown.
#[cfg(test)]
pub(crate) type HookEdit =
    fn(&mut Vec<serde_json::Value>, &mut Vec<grapt_provider::ToolDefinition>);

#[cfg(test)]
pub(super) fn apply_edit(
    edit: HookEdit,
    input: &mut Vec<grapt_provider::CodexInputItem>,
    tools: &mut Vec<grapt_provider::ToolDefinition>,
    boundary: &mut RequestBoundary,
) -> Result<(), ContextHookError> {
    let (mut system, messages, structural) = project_context_input(input);
    edit(&mut system, tools);
    let value = serde_json::json!({
        "system":system, "messages":messages, "tools":project_tools(tools)?,
    });
    take_hooked(
        &value,
        (structural, &value["messages"]),
        input,
        tools,
        boundary,
    )
}

/// The notices naming each skipped plugin's missing context. Send adds them
/// beside any history a compaction rebuilds too, so they join its overlay.
fn skipped_notices(
    skipped: Vec<String>,
    boundary: &mut RequestBoundary,
) -> Vec<grapt_provider::CodexInputItem> {
    let notices: Vec<_> = skipped
        .into_iter()
        .map(|warning| {
            grapt_provider::CodexInputItem::Message(grapt_provider::InputMessage {
                role: grapt_provider::MessageRole::User,
                content: format!("[Harness notice: {warning}]"),
            })
        })
        .collect();
    boundary.overlay.extend(notices.iter().cloned());
    notices
}

/// The tool definitions a context hook's result leaves, in their original order.
impl From<ContextHookError> for PlanRefusal {
    fn from(error: ContextHookError) -> Self {
        Self::from_source(error)
    }
}

fn project_tools(
    tools: &[grapt_provider::ToolDefinition],
) -> Result<serde_json::Map<String, serde_json::Value>, ContextHookError> {
    let mut tool_map = serde_json::Map::new();
    for tool in tools.iter() {
        let schema: serde_json::Value =
            serde_json::from_str(&tool.input_schema).map_err(|source| {
                ContextHookError::ToolSchema {
                    name: tool.name.clone(),
                    source,
                }
            })?;
        tool_map.insert(
            tool.name.clone(),
            serde_json::json!({"description":tool.description,"input":schema}),
        );
    }
    Ok(tool_map)
}

fn updated_tools(
    tools: &[grapt_provider::ToolDefinition],
    value: &serde_json::Value,
) -> Result<Vec<grapt_provider::ToolDefinition>, ContextHookError> {
    let transformed_tools = value
        .get("tools")
        .and_then(serde_json::Value::as_object)
        .ok_or(ContextHookError::ToolMap)?;
    let mut updated_tools = Vec::new();
    for tool in tools.iter() {
        let Some(updated) = transformed_tools.get(&tool.name) else {
            continue;
        };
        let description = match updated.get("description") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(value)) => Some(value.clone()),
            Some(_) => return Err(ContextHookError::ToolDescription(tool.name.clone())),
        };
        // A callback may hand back a schema the provider cannot carry, including
        // none at all. That is the tool-eligibility owner's decision, not this
        // transport's: pass the value through and let the final judgement name
        // it per definition, so one bad definition is excluded rather than
        // ending the whole turn.
        let schema = updated.get("input").unwrap_or(&serde_json::Value::Null);
        updated_tools.push(grapt_provider::ToolDefinition {
            input_format: tool.input_format.clone(),
            name: tool.name.clone(),
            description,
            input_schema: serde_json::to_string(schema)?,
        });
    }
    Ok(updated_tools)
}

/// Where each item of `before` past its system prefix stands in `after`,
/// for every item a hook left unchanged in order (including items between
/// prepended, inserted, or appended edits). Edited or removed items map to
/// `None`.
fn unchanged_positions(
    before: &[grapt_provider::CodexInputItem],
    after: &[grapt_provider::CodexInputItem],
    old_prefix: usize,
    new_prefix: usize,
) -> impl Fn(usize) -> Option<usize> {
    let old = before.get(old_prefix..).unwrap_or_default();
    let new = after.get(new_prefix..).unwrap_or_default();
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = (old[head..].iter().rev())
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_mid = &old[head..old.len() - tail];
    let new_mid = &new[head..new.len() - tail];
    let middle = match_unchanged(old_mid, new_mid);
    let (old_len, new_len) = (before.len(), after.len());
    move |index| {
        let at = index.checked_sub(old_prefix)?;
        if at < head {
            return Some(new_prefix + at);
        }
        if let Some(from_end) = old_len
            .checked_sub(index)
            .filter(|n| (1..=tail).contains(n))
        {
            return Some(new_len - from_end);
        }
        middle
            .get(at - head)
            .copied()
            .flatten()
            .map(|offset| new_prefix + head + offset)
    }
}

/// Monotonic exact-item correspondence between `old` and `new`, using LCS when
/// bounded and greedy forward matching for very large slices.
fn match_unchanged<T: PartialEq>(old: &[T], new: &[T]) -> Vec<Option<usize>> {
    let (m, n) = (old.len(), new.len());
    let mut map = vec![None; m];
    if m == 0 || n == 0 {
        return map;
    }
    if m.saturating_mul(n) > 300_000 {
        let mut cursor = 0;
        for (i, item) in old.iter().enumerate() {
            if let Some(rel) = new[cursor..].iter().position(|candidate| candidate == item) {
                map[i] = Some(cursor + rel);
                cursor += rel + 1;
            }
        }
        return map;
    }
    let cols = n + 1;
    let mut dp = vec![0u32; (m + 1) * cols];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * cols + j] = if old[i] == new[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        if old[i] == new[j] {
            map[i] = Some(j);
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            i += 1;
        } else {
            j += 1;
        }
    }
    map
}

/// The items a hook is shown as `system`: a layered prefix through its runtime
/// context, or else every leading System message.
fn system_prefix_len(input: &[grapt_provider::CodexInputItem]) -> usize {
    let leading = input
        .iter()
        .take_while(|item| {
            matches!(item, grapt_provider::CodexInputItem::Message(message)
                if message.role.is_instruction())
        })
        .count();
    input[..leading]
        .iter()
        .position(|item| runtime_context(item).is_some())
        .map_or(leading, |runtime| runtime + 1)
}

fn runtime_context(item: &grapt_provider::CodexInputItem) -> Option<&str> {
    match item {
        grapt_provider::CodexInputItem::Message(message)
            if message.role == grapt_provider::MessageRole::RuntimeContext =>
        {
            Some(&message.content)
        }
        _ => None,
    }
}

fn project_context_input(
    input: &[grapt_provider::CodexInputItem],
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>, bool) {
    let mut system = Vec::new();
    let mut messages = Vec::new();
    let mut structural = false;
    let prefix_len = system_prefix_len(input);
    for (index, item) in input.iter().enumerate() {
        match item {
            grapt_provider::CodexInputItem::Message(message) if index < prefix_len => {
                system.push(serde_json::json!({"type":"text","text":message.content}));
            }
            grapt_provider::CodexInputItem::Message(message) => {
                messages.push(serde_json::json!({
                    "role":match message.role {
                        grapt_provider::MessageRole::System
                        | grapt_provider::MessageRole::RuntimeContext => "system",
                        grapt_provider::MessageRole::User => "user",
                        grapt_provider::MessageRole::Assistant => "assistant",
                    },
                    "content":[{"type":"text","text":message.content}],
                }));
            }
            _ => structural = true,
        }
    }
    (system, messages, structural)
}

fn transformed_input(
    input: &[grapt_provider::CodexInputItem],
    value: &serde_json::Value,
    structural: bool,
    original_messages: &serde_json::Value,
) -> Result<Vec<grapt_provider::CodexInputItem>, ContextHookError> {
    let transformed_system = value
        .get("system")
        .and_then(serde_json::Value::as_array)
        .filter(|rows| rows.len() <= MAX_HOOK_ITEMS)
        .ok_or(ContextHookError::SystemArray)?;
    let transformed_messages = value
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .filter(|rows| rows.len() <= MAX_HOOK_ITEMS)
        .ok_or(ContextHookError::MessagesArray)?;
    if structural && value.get("messages") != Some(original_messages) {
        return Err(ContextHookError::StructuralRewrite);
    }
    let prefix_len = system_prefix_len(input);
    // The runtime context keeps its place at the end of the prefix, after any
    // instruction a hook adds. A part the hook rewrote may now carry its own
    // instructions, so it is sent with their authority.
    let runtime = input[..prefix_len].last().and_then(runtime_context);
    let mut closing = None;
    let mut transformed = Vec::new();
    for part in transformed_system {
        let text = part
            .get("text")
            .and_then(serde_json::Value::as_str)
            .ok_or(ContextHookError::SystemPart)?;
        if closing.is_none() && runtime == Some(text) {
            closing = input[..prefix_len].last().cloned();
            continue;
        }
        transformed.push(grapt_provider::CodexInputItem::Message(
            grapt_provider::InputMessage {
                role: grapt_provider::MessageRole::System,
                content: text.to_owned(),
            },
        ));
    }
    transformed.extend(closing);
    if structural {
        // Instruction epochs are System messages in the history tail. A hook
        // may transform the initial prefix without moving or deleting those epochs.
        transformed.extend(input.iter().skip(prefix_len).cloned());
    } else {
        for message in transformed_messages {
            let role = match message.get("role").and_then(serde_json::Value::as_str) {
                Some("system") => grapt_provider::MessageRole::System,
                Some("user") => grapt_provider::MessageRole::User,
                Some("assistant") => grapt_provider::MessageRole::Assistant,
                _ => return Err(ContextHookError::MessageRole),
            };
            let content = message
                .get("content")
                .and_then(serde_json::Value::as_array)
                .ok_or(ContextHookError::MessageContent)?;
            for part in content {
                let text = part
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .ok_or(ContextHookError::MessagePart)?;
                transformed.push(grapt_provider::CodexInputItem::Message(
                    grapt_provider::InputMessage {
                        role,
                        content: text.to_owned(),
                    },
                ));
            }
        }
    }
    Ok(transformed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_provider::{CodexInputItem, InputMessage, MessageRole, ReasoningEffort};
    use serde_json::json;
    use std::error::Error;

    #[test]
    fn an_unchanged_hook_preserves_instruction_epochs_and_generation_controls(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let message = |role, text: &str| {
            CodexInputItem::Message(InputMessage {
                role,
                content: text.to_owned(),
            })
        };
        let input = vec![
            message(MessageRole::System, "initial instructions"),
            message(MessageRole::User, "first request"),
            CodexInputItem::AssistantResponseStart,
            message(MessageRole::Assistant, "first answer"),
            message(MessageRole::System, "updated instructions"),
            CodexInputItem::EffortUpdate(ReasoningEffort::High),
            message(MessageRole::User, "second request"),
        ];
        let (system, messages, structural) = project_context_input(&input);
        assert_eq!(
            system,
            vec![json!({"type":"text","text":"initial instructions"})]
        );
        assert!(messages.iter().any(|message| message["role"] == "system"));
        let original_messages = serde_json::Value::Array(messages.clone());
        let mut value = json!({"system":system,"messages":messages});
        assert_eq!(
            transformed_input(&input, &value, structural, &original_messages)?,
            input
        );
        value["messages"] = json!([]);
        assert!(transformed_input(&input, &value, structural, &original_messages).is_err());
        Ok(())
    }

    /// The runtime context stays last behind what a hook adds, and an update
    /// opening the history stays history whether or not the hook keeps it.
    #[test]
    fn a_hook_keeps_the_runtime_context_closing_a_layered_prefix() -> Result<(), Box<dyn Error>> {
        let message = |role, text: &str| {
            let content = text.to_owned();
            CodexInputItem::Message(InputMessage { role, content })
        };
        let system = |text| message(MessageRole::System, text);
        let runtime = message(MessageRole::RuntimeContext, "runtime");
        let history = [system("update"), CodexInputItem::AssistantResponseStart];
        let input = [&[system("base"), runtime.clone()], &history[..]].concat();
        let (shown, messages, structural) = project_context_input(&input);
        assert_eq!(shown.len(), 2);
        let messages = serde_json::Value::Array(messages);
        for (returned, prefix) in [
            (
                vec!["base", "runtime"],
                vec![system("base"), runtime.clone()],
            ),
            (
                vec!["base", "runtime", "added"],
                vec![system("base"), system("added"), runtime],
            ),
            (
                vec!["base", "edited"],
                vec![system("base"), system("edited")],
            ),
            (vec!["base"], vec![system("base")]),
        ] {
            let parts: Vec<_> = returned.iter().map(|text| json!({"text":text})).collect();
            let value = json!({"system":parts,"messages":messages});
            let sent = transformed_input(&input, &value, structural, &messages)?;
            assert_eq!(sent, [prefix, history.to_vec()].concat());
        }
        Ok(())
    }

    /// A skipped plugin's notice is sent beside the durable conversation, so
    /// the request a compaction leaves is sized with it, after whatever the
    /// overlay already held.
    #[test]
    fn a_skipped_hook_notice_joins_the_overlay() {
        let earlier = CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: "turn context".into(),
        });
        let mut boundary = RequestBoundary {
            history_start: 0,
            protected_from: 0,
            turn_end: 1,
            shortened_retained_users: std::collections::BTreeSet::new(),
            provenance: Default::default(),
            overlay: vec![earlier.clone()],
            unknown_notices: Vec::new(),
            mail: Vec::new(),
        };
        let notices = skipped_notices(vec!["plugin a context hook failed".into()], &mut boundary);
        assert_eq!(notices.len(), 1);
        assert_eq!(boundary.overlay, [vec![earlier], notices].concat());
    }

    /// A hook that appends leaves the earlier messages as they were, so a
    /// failed input's notice and history mail keep their origin and the
    /// request still withdraws `read_history` from them; only a message the
    /// hook edits loses its origin.
    #[test]
    fn a_hook_keeps_the_origins_of_the_messages_it_left_unchanged() {
        let message = |role, text: &str| {
            CodexInputItem::Message(InputMessage {
                role,
                content: text.to_owned(),
            })
        };
        let user = |text: &str| message(MessageRole::User, text);
        let before = vec![
            message(MessageRole::System, "rules"),
            user("notice"),
            user("mail"),
            user("now"),
        ];
        let after_hook = |after: &[CodexInputItem]| {
            let mut boundary = RequestBoundary {
                history_start: 1,
                protected_from: 3,
                turn_end: 4,
                shortened_retained_users: [1].into(),
                provenance: crate::context_projection::Provenance {
                    mail: [2].into(),
                    ..Default::default()
                },
                overlay: Vec::new(),
                unknown_notices: Vec::new(),
                mail: Vec::new(),
            };
            boundary.after_hook(1, 1, false, unchanged_positions(&before, after, 1, 1));
            (boundary.shortened_retained_users, boundary.provenance.mail)
        };
        let appended = [before.clone(), vec![user("hook note")]].concat();
        assert_eq!(after_hook(&appended), ([1].into(), [2].into()));
        let wrapped = [
            vec![before[0].clone(), user("pre")],
            before[1..].to_vec(),
            vec![user("post")],
        ]
        .concat();
        assert_eq!(after_hook(&wrapped), ([2].into(), [3].into()));
        let mut edited = before.clone();
        edited[2] = user("rewritten");
        assert_eq!(after_hook(&edited), ([1].into(), [].into()));
        let mut big_before = vec![message(MessageRole::System, "rules"), user("moved")];
        big_before.extend((0..500).map(|i| user(&format!("item-{i}"))));
        let mut big_after = vec![message(MessageRole::System, "rules"), user("pre")];
        big_after.extend(big_before[2..].iter().cloned());
        big_after.push(user("moved"));
        let map = unchanged_positions(&big_before, &big_after, 1, 1);
        assert_eq!(map(2), Some(2));
        assert_eq!(map(501), Some(501));
    }

    #[test]
    fn invalid_tool_schema_keeps_the_hook_and_json_causes_in_the_plan_refusal(
    ) -> Result<(), Box<dyn Error>> {
        let error = project_tools(&[grapt_provider::ToolDefinition {
            input_format: grapt_provider::ToolInputFormat::Json,
            name: "schema_fixture".into(),
            description: None,
            input_schema: "{".into(),
        }])
        .map_err(PlanRefusal::from)
        .err()
        .ok_or("the hook accepted an invalid JSON schema")?;
        let hook = error
            .source()
            .and_then(|cause| cause.downcast_ref::<ContextHookError>())
            .ok_or("context hook cause was lost")?;
        assert!(
            matches!(hook, ContextHookError::ToolSchema { name, .. } if name == "schema_fixture")
        );
        let json = hook
            .source()
            .and_then(|cause| cause.downcast_ref::<serde_json::Error>())
            .ok_or("JSON cause was lost")?;
        assert!(json.is_eof());
        assert_eq!(
            error.to_string(),
            format!("tool schema_fixture has invalid input schema: {json}")
        );
        Ok(())
    }
}
