// Upstream copyright and MIT license: see THIRD_PARTY_NOTICES.md.
// Modified by Grapt: retain System authority, refuse impossible placements,
// and reuse the existing typed tool-call/result validator.
//! Messages projection; tool results retain their exact call association.

use std::collections::BTreeSet;

use crate::wire::{message, object};
use crate::{CodexInputItem, MessageRole};
use serde_json::{json, Value};

#[cfg(test)]
pub(super) fn project(
    input: &[CodexInputItem],
    system_updates: bool,
) -> Result<(Vec<&str>, Vec<Value>), &'static str> {
    project_with_effort(
        input,
        if system_updates {
            SystemPlacement::InPlace
        } else {
            SystemPlacement::LeadingOnly
        },
        &crate::request_effort::Projection {
            baseline: None,
            updates: false,
        },
        None,
    )
    .map(|projection| (projection.system, projection.messages))
}

/// Where a System message that follows conversation history goes.
#[derive(Clone, Copy)]
pub(super) enum SystemPlacement {
    /// It has no place: the request is refused.
    LeadingOnly,
    /// It keeps its position among the messages.
    InPlace,
    /// It joins the leading System text.
    Hoisted,
}

pub(super) struct ProjectedInput<'a> {
    pub(super) system: Vec<&'a str>,
    pub(super) messages: Vec<Value>,
    pub(super) cache_prefix_end: Option<usize>,
    pub(super) preserved_prefix_end: Option<usize>,
}

pub(super) fn project_with_effort<'a>(
    input: &'a [CodexInputItem],
    placement: SystemPlacement,
    effort: &crate::request_effort::Projection,
    preserved_prefix_items: Option<usize>,
) -> Result<ProjectedInput<'a>, &'static str> {
    let mut established = effort.baseline;
    let mut committed = effort.baseline;
    let mut boundary_before_effort = false;
    let mut projection = MessageProjection::default();
    let mut preserved_prefix_end = None;
    for (index, item) in input.iter().enumerate() {
        if preserved_prefix_items == Some(index) {
            release_updates(&mut projection.messages, &mut projection.updates)?;
            if !projection.messages.is_empty() {
                preserved_prefix_end = Some(projection.messages.len());
            }
        }
        if let CodexInputItem::EffortUpdate(value) = item {
            if effort.updates && established != Some(*value) {
                if !value.native() || !projection.pending.is_empty() {
                    return Err("invalid native effort update or incomplete tool group");
                }
                // Coalesce consecutive effort-only controls and suppress
                // net-zero A -> B -> A transitions.
                if projection.messages.last().is_some_and(is_effort_control) {
                    projection.messages.pop();
                } else {
                    committed = established;
                    boundary_before_effort = projection.boundary;
                }
                if committed != Some(*value) {
                    // Effort-only System controls are valid before User input and
                    // do not obey content-bearing System placement rules.
                    projection.messages.push(
                        json!({"role":"system","content":[],"output_config":{"effort":value.as_str()}}),
                    );
                    projection.boundary = true;
                } else {
                    projection.boundary = boundary_before_effort;
                }
            }
            established = Some(*value);
            continue;
        }
        if let Some((role, block)) = projection.block(item, placement)? {
            projection.push(role, block)?;
        }
    }
    if !projection.pending.is_empty() {
        return Err("Anthropic history has unresolved tool calls");
    }
    release_updates(&mut projection.messages, &mut projection.updates)?;
    if preserved_prefix_items == Some(input.len()) && !projection.messages.is_empty() {
        preserved_prefix_end = Some(projection.messages.len());
    }
    Ok(ProjectedInput {
        system: projection.system,
        messages: projection.messages,
        cache_prefix_end: projection.cache_prefix_end,
        preserved_prefix_end,
    })
}

fn is_effort_control(message: &Value) -> bool {
    message["role"] == "system"
        && message["content"].as_array().is_some_and(Vec::is_empty)
        && message.get("output_config").is_some()
}

#[derive(Default)]
struct MessageProjection<'a> {
    system: Vec<&'a str>,
    updates: Vec<&'a str>,
    messages: Vec<Value>,
    pending: BTreeSet<&'a grapt_types::ToolCallId>,
    calls: BTreeSet<&'a grapt_types::ToolCallId>,
    results_started: bool,
    boundary: bool,
    cache_prefix_end: Option<usize>,
}

impl<'a> MessageProjection<'a> {
    fn block(
        &mut self,
        item: &'a CodexInputItem,
        placement: SystemPlacement,
    ) -> Result<Option<(&'static str, Value)>, &'static str> {
        let block = match item {
            CodexInputItem::EffortUpdate(_) => return Err("unexpected effort control"),
            CodexInputItem::UserTurnStart => {
                if !self.pending.is_empty() {
                    return Err("Anthropic user turn starts before its preceding results");
                }
                release_updates(&mut self.messages, &mut self.updates)?;
                self.cache_prefix_end = Some(self.messages.len());
                self.boundary = true;
                return Ok(None);
            }
            CodexInputItem::AssistantResponseStart => {
                if !self.pending.is_empty() {
                    return Err("Anthropic response starts before its preceding results");
                }
                self.boundary = true;
                return Ok(None);
            }
            CodexInputItem::CompatibleReasoning(_) => {
                return Err("compatible reasoning requires its declared protocol")
            }
            CodexInputItem::CompactionTrigger => {
                return Err("a compaction trigger requires the OpenAI Responses protocol")
            }
            CodexInputItem::ProviderReplay(replay) => {
                if !self.pending.is_empty() && self.results_started {
                    return Err("Anthropic replay interrupts unresolved tool results");
                }
                if let Some(call) = replay.native_search_call() {
                    if !self.calls.insert(call) {
                        return Err("Anthropic history contains a duplicate tool call");
                    }
                }
                (
                    "assistant",
                    replay
                        .anthropic_block()
                        .ok_or("signed replay requires its original protocol")?,
                )
            }
            CodexInputItem::Message(message) => return self.text(message, placement),
            CodexInputItem::ImageUser { text, images } => {
                if !self.pending.is_empty() {
                    return Err("Anthropic image input interrupts unresolved tool results");
                }
                (
                    "user",
                    Value::Array(super::image_content::anthropic(text.as_str(), images)),
                )
            }
            CodexInputItem::ImageToolOutput {
                call,
                output,
                images,
            } => {
                if !self.pending.remove(call) {
                    return Err("Anthropic image tool result has no pending call");
                }
                self.results_started = true;
                let content = super::image_content::anthropic(output.as_str(), images);
                let mut result =
                    json!({"type":"tool_result","tool_use_id":call.as_str(),"is_error":false});
                result["content"] = Value::Array(content);
                ("user", result)
            }
            CodexInputItem::ToolCall {
                call,
                tool,
                arguments,
            }
            | CodexInputItem::TextToolCall {
                call,
                tool,
                input: arguments,
            } => {
                let arguments: Value = if matches!(item, CodexInputItem::TextToolCall { .. }) {
                    json!({"input":arguments.as_str()})
                } else {
                    arguments.object_value()
                };
                self.call(call, tool, arguments)?
            }
            CodexInputItem::ToolOutput {
                call,
                output,
                is_error,
            } => {
                if !self.pending.remove(call) {
                    return Err("Anthropic tool result has no pending call");
                }
                self.results_started = true;
                (
                    "user",
                    json!({"type":"tool_result","tool_use_id":call.as_str(),
                    "content":output.as_str(),"is_error":is_error}),
                )
            }
        };
        Ok(Some(block))
    }

    fn text(
        &mut self,
        message: &'a crate::InputMessage,
        placement: SystemPlacement,
    ) -> Result<Option<(&'static str, Value)>, &'static str> {
        if message.role.is_instruction() {
            if self.messages.is_empty() {
                self.system.push(message.content.as_str());
                return Ok(None);
            }
            match placement {
                SystemPlacement::LeadingOnly => {
                    return Err("Anthropic system instructions must precede conversation history");
                }
                SystemPlacement::InPlace if !self.pending.is_empty() => {
                    return Err("Anthropic system update splits tool calls and results");
                }
                SystemPlacement::InPlace => self.updates.push(message.content.as_str()),
                SystemPlacement::Hoisted => self.system.push(message.content.as_str()),
            }
            return Ok(None);
        }
        if !self.pending.is_empty() && (message.role == MessageRole::User || self.results_started) {
            return Err("Anthropic tool results must immediately follow their calls");
        }
        Ok(Some((
            match message.role {
                MessageRole::Assistant => "assistant",
                MessageRole::User => "user",
                MessageRole::System | MessageRole::RuntimeContext => {
                    return Err("unexpected system message")
                }
            },
            json!({"type":"text","text":message.content}),
        )))
    }

    fn call(
        &mut self,
        call: &'a grapt_types::ToolCallId,
        tool: &grapt_config::policy::ToolName,
        arguments: Value,
    ) -> Result<(&'static str, Value), &'static str> {
        if self.results_started && !self.pending.is_empty() {
            return Err("Anthropic tool result group is incomplete");
        }
        if !self.calls.insert(call) {
            return Err("Anthropic history contains a duplicate tool call");
        }
        self.pending.insert(call);
        self.results_started = false;
        Ok((
            "assistant",
            object([
                ("type", "tool_use".into()),
                ("id", call.as_str().into()),
                ("name", tool.as_str().into()),
                ("input", arguments),
            ]),
        ))
    }

    fn push(&mut self, role: &str, block: Value) -> Result<(), &'static str> {
        if role == "assistant" {
            release_updates(&mut self.messages, &mut self.updates)?;
        }
        if let Some(previous) = self
            .messages
            .last_mut()
            .filter(|previous| !self.boundary && previous["role"] == role)
        {
            let Some(content) = previous["content"].as_array_mut() else {
                return Err("Anthropic content projection is not an array");
            };
            match block {
                Value::Array(blocks) => content.extend(blocks),
                block => content.push(block),
            }
        } else {
            let blocks = match block {
                Value::Array(blocks) => blocks,
                block => vec![block],
            };
            self.messages.push(message(role, blocks));
        }
        self.boundary = false;
        Ok(())
    }
}

fn release_updates(messages: &mut Vec<Value>, updates: &mut Vec<&str>) -> Result<(), &'static str> {
    if updates.is_empty() {
        return Ok(());
    }
    // Content-bearing System messages must be between a complete user turn
    // and the next assistant turn, or end the array. Never lower them to User.
    if messages
        .iter()
        .rev()
        .find(|message| message["role"] != "system")
        .is_none_or(|message| message["role"] != "user")
    {
        return Err("Anthropic system update requires a complete user turn");
    }
    for text in updates.drain(..) {
        messages.push(json!({"role":"system","content":[{"type":"text","text":text}]}));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CodexToolText, InputMessage, ToolName};
    use grapt_types::ToolCallId;

    fn exchange() -> Result<Vec<CodexInputItem>, Box<dyn std::error::Error>> {
        let call = ToolCallId::new("call_pc").ok_or("call")?;
        Ok(vec![
            InputMessage {
                role: MessageRole::System,
                content: "PC instructions".into(),
            }
            .into(),
            InputMessage {
                role: MessageRole::User,
                content: "inspect".into(),
            }
            .into(),
            CodexInputItem::ToolCall {
                call: call.clone(),
                tool: ToolName::new("read_file").ok_or("tool")?,
                arguments: CodexToolText::try_new("{\"path\":\"a\"}".into())?,
            },
            CodexInputItem::ToolOutput {
                call,
                output: CodexToolText::try_new("denied".into())?,
                is_error: true,
            },
        ])
    }

    #[test]
    fn pc_anthropic_projects_instructions_and_failed_tool_association(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let input = exchange()?;
        let (system, messages) = project(&input, false)?;
        assert_eq!(system, vec!["PC instructions"]);
        assert_eq!(
            messages,
            vec![
                json!({"role":"user","content":[{"type":"text","text":"inspect"}]}),
                json!({"role":"assistant","content":[{"type":"tool_use","id":"call_pc","name":"read_file","input":{"path":"a"}}]}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"call_pc","content":"denied","is_error":true}]}),
            ]
        );
        Ok(())
    }

    #[test]
    fn pc_anthropic_refuses_missing_and_misordered_tool_history(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let input = exchange()?;
        assert!(project(&input[..3], false).is_err());
        let mut wrong = input.clone();
        wrong.swap(2, 3);
        assert!(project(&wrong, false).is_err());
        let mut wrong = input.clone();
        wrong.insert(
            3,
            InputMessage {
                role: MessageRole::User,
                content: "interrupt".into(),
            }
            .into(),
        );
        assert!(project(&wrong, false).is_err());
        Ok(())
    }

    #[test]
    fn pc_anthropic_preserves_text_after_tool_use_in_the_same_assistant_message(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut input = exchange()?;
        input.insert(
            3,
            InputMessage {
                role: MessageRole::Assistant,
                content: "checking now".into(),
            }
            .into(),
        );
        let (_, messages) = project(&input, false)?;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1]["content"][0]["type"], "tool_use");
        assert_eq!(
            messages[1]["content"][1],
            json!({"type":"text","text":"checking now"})
        );
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_pc");
        Ok(())
    }
    fn text(role: MessageRole, content: &str) -> CodexInputItem {
        InputMessage {
            role,
            content: content.into(),
        }
        .into()
    }

    #[test]
    fn system_updates_follow_the_complete_user_turn_and_keep_their_role(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let input = vec![
            text(MessageRole::System, "baseline"),
            text(MessageRole::User, "first"),
            text(MessageRole::Assistant, "answer"),
            text(MessageRole::System, "new policy"),
            text(MessageRole::User, "second"),
            text(MessageRole::User, "more input"),
        ];
        let (system, messages) = project(&input, true)?;
        assert_eq!(system, ["baseline"]);
        assert_eq!(
            messages
                .iter()
                .map(|message| message["role"].as_str())
                .collect::<Vec<_>>(),
            [
                Some("user"),
                Some("assistant"),
                Some("user"),
                Some("system")
            ]
        );
        assert_eq!(
            messages[2]["content"]
                .as_array()
                .ok_or("user content")?
                .len(),
            2
        );
        assert_eq!(messages[3]["content"][0]["text"], "new policy");
        let mut continued = input;
        continued.push(text(MessageRole::Assistant, "next answer"));
        continued.push(text(MessageRole::User, "third"));
        let (_, next) = project(&continued, true)?;
        assert_eq!(next[..messages.len()], messages);
        let unchanged = crate::request_effort::Projection {
            baseline: None,
            updates: false,
        };
        let hoisted = project_with_effort(&continued, SystemPlacement::Hoisted, &unchanged, None)?;
        assert_eq!(hoisted.system, ["baseline", "new policy"]);
        assert!(hoisted.messages.iter().all(|item| item["role"] != "system"));
        Ok(())
    }

    #[test]
    fn system_updates_do_not_split_tools_or_become_user_text(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut input = exchange()?;
        input.push(text(MessageRole::System, "updated after results"));
        let (_, messages) = project(&input, true)?;
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
        assert_eq!(messages[3]["role"], "system");
        assert!(project(&input, false).is_err());
        input.insert(3, text(MessageRole::System, "cannot split"));
        assert!(project(&input, true).is_err());
        let impossible = [
            text(MessageRole::User, "question"),
            text(MessageRole::Assistant, "answer"),
            text(MessageRole::System, "no following user"),
        ];
        assert!(project(&impossible, true).is_err());
        Ok(())
    }

    #[test]
    fn consecutive_effort_controls_coalesce_and_suppress_net_zero() -> Result<(), &'static str> {
        use crate::ReasoningEffort::{High, Max, Medium};
        let eff = crate::request_effort::Projection {
            baseline: Some(Medium),
            updates: true,
        };
        let run = |items: &[CodexInputItem]| {
            project_with_effort(items, SystemPlacement::InPlace, &eff, None).map(|p| p.messages)
        };
        let coalesced = run(&[
            text(MessageRole::User, "u1"),
            CodexInputItem::EffortUpdate(High),
            CodexInputItem::EffortUpdate(Max),
            text(MessageRole::User, "u2"),
        ])?;
        assert_eq!(
            coalesced[1],
            json!({"role":"system","content":[],"output_config":{"effort":"max"}})
        );
        assert_eq!(coalesced.len(), 3);
        let noop = run(&[
            text(MessageRole::User, "u1"),
            CodexInputItem::EffortUpdate(High),
            CodexInputItem::EffortUpdate(Medium),
            text(MessageRole::User, "u2"),
        ])?;
        assert!(noop.len() == 1 && noop[0]["role"] == "user");
        Ok(())
    }
}
