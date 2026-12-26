//! Replay and boundary validation for warm prefixes preserved across compaction.

use std::collections::BTreeSet;
use std::fmt;

use grapt_types::ToolCallId;

use crate::protocol::ProtocolFamily;
use crate::{CodexInputItem, MessageRole};

use crate::replay::{CompactionTarget, ProviderReplay};

/// Wire-facing role at the end of a validated preserved prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefixTailRole {
    User,
    ToolResult,
    Assistant,
}

/// Structural summary of a validated preserved prefix `[0..prefix_end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreservedPrefixSummary {
    pub item_count: usize,
    pub has_user_input: bool,
    pub has_completed_exchange: bool,
    pub tail_role: PrefixTailRole,
    pub tail_has_reasoning: bool,
}

/// Why a candidate prefix `[0..prefix_end)` cannot be preserved verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreservedPrefixError {
    Empty,
    ContainsCompactionTrigger,
    ContainsCompactionReplay,
    DuplicateToolCall,
    OrphanToolResult,
    IncompleteToolGroup,
    ToolResultInterrupted,
    ToolOutsideResponseGroup,
    StrandedReasoning,
    DanglingControlItem,
    IncompatibleReplayTarget,
    IncompatibleEffortUpdate,
    IncompatibleCompatibleReasoning,
    MixedReplayFamilies,
    MissingConversationTurn,
}

impl fmt::Display for PreservedPrefixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "preserved prefix is empty",
            Self::ContainsCompactionTrigger => "preserved prefix contains a compaction trigger",
            Self::ContainsCompactionReplay => "preserved prefix contains a compaction item",
            Self::DuplicateToolCall => "preserved prefix repeats a tool call identity",
            Self::OrphanToolResult => "preserved prefix contains a tool result without its call",
            Self::IncompleteToolGroup => "preserved prefix has dangling unresolved tool calls",
            Self::ToolResultInterrupted => "preserved prefix interrupts tool results",
            Self::ToolOutsideResponseGroup => {
                "preserved prefix has a tool exchange outside its response group"
            }
            Self::StrandedReasoning => {
                "preserved prefix has an assistant response with reasoning only"
            }
            Self::DanglingControlItem => "preserved prefix ends on a control or marker item",
            Self::IncompatibleReplayTarget => {
                "preserved prefix replay does not match the selected target"
            }
            Self::IncompatibleEffortUpdate => {
                "preserved prefix effort update is unsupported by the selected protocol"
            }
            Self::IncompatibleCompatibleReasoning => {
                "preserved prefix compatible reasoning is unsupported by the selected protocol"
            }
            Self::MixedReplayFamilies => {
                "preserved prefix mixes incompatible provider replay families"
            }
            Self::MissingConversationTurn => {
                "preserved prefix has no conversation items to anchor a boundary"
            }
        })
    }
}

impl std::error::Error for PreservedPrefixError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayKindFamily {
    Anthropic,
    Bedrock,
    Gemini,
    Responses,
}

fn replay_kind_family(replay: &ProviderReplay) -> ReplayKindFamily {
    if replay.is_bedrock_thinking() {
        ReplayKindFamily::Bedrock
    } else if replay.is_gemini() {
        ReplayKindFamily::Gemini
    } else if replay.is_responses_reasoning()
        || replay.is_responses_compaction()
        || (replay.native_search_call().is_some() && !replay.is_anthropic_search())
    {
        ReplayKindFamily::Responses
    } else {
        ReplayKindFamily::Anthropic
    }
}

fn replay_matches_target(replay: &ProviderReplay, target: &CompactionTarget) -> bool {
    let protocol = match replay_kind_family(replay) {
        ReplayKindFamily::Bedrock => target.family() == ProtocolFamily::BedrockConverse,
        ReplayKindFamily::Gemini => matches!(
            target.family(),
            ProtocolFamily::GoogleGemini | ProtocolFamily::VertexGemini
        ),
        ReplayKindFamily::Responses => matches!(
            target.family(),
            ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex
        ),
        ReplayKindFamily::Anthropic => target.family().is_anthropic(),
    };
    protocol && replay.matches_effort(target.model(), target.effort_policy())
}

#[derive(Default)]
struct PrefixScan<'a> {
    uses_response_groups: bool,
    active_response: bool,
    results_started: bool,
    response_has_reasoning: bool,
    response_has_non_reasoning: bool,
    pending: BTreeSet<&'a ToolCallId>,
    seen_calls: BTreeSet<&'a ToolCallId>,
    replay_family: Option<ReplayKindFamily>,
    has_user_input: bool,
    has_completed_exchange: bool,
    tail_role: Option<PrefixTailRole>,
    tail_has_reasoning: bool,
    ended_on_control: bool,
}

impl<'a> PrefixScan<'a> {
    fn close_response(&mut self) -> Result<(), PreservedPrefixError> {
        if !self.pending.is_empty() {
            return Err(PreservedPrefixError::IncompleteToolGroup);
        }
        if self.response_has_reasoning && !self.response_has_non_reasoning {
            return Err(PreservedPrefixError::StrandedReasoning);
        }
        if self.has_user_input && self.response_has_non_reasoning {
            self.has_completed_exchange = true;
        }
        self.active_response = false;
        self.results_started = false;
        self.response_has_reasoning = false;
        self.response_has_non_reasoning = false;
        Ok(())
    }

    fn record_replay_family(
        &mut self,
        family: ReplayKindFamily,
    ) -> Result<(), PreservedPrefixError> {
        if self.replay_family.is_some_and(|prior| prior != family) {
            return Err(PreservedPrefixError::MixedReplayFamilies);
        }
        self.replay_family = Some(family);
        Ok(())
    }

    fn ensure_not_interrupting_results(&mut self) -> Result<(), PreservedPrefixError> {
        if self.results_started {
            if !self.pending.is_empty() || self.uses_response_groups {
                return Err(PreservedPrefixError::ToolResultInterrupted);
            }
            self.close_response()?;
        }
        Ok(())
    }

    fn visit_replay(
        &mut self,
        replay: &'a ProviderReplay,
        target: Option<&CompactionTarget>,
    ) -> Result<(), PreservedPrefixError> {
        if replay.is_responses_compaction() {
            return Err(PreservedPrefixError::ContainsCompactionReplay);
        }
        if let Some(target) = target {
            if !replay_matches_target(replay, target) {
                return Err(PreservedPrefixError::IncompatibleReplayTarget);
            }
        }
        self.record_replay_family(replay_kind_family(replay))?;
        self.ensure_not_interrupting_results()?;
        if let Some(call) = replay.native_search_call() {
            if !self.seen_calls.insert(call) {
                return Err(PreservedPrefixError::DuplicateToolCall);
            }
        }
        if replay.is_reasoning() {
            self.response_has_reasoning = true;
            self.tail_has_reasoning = true;
            self.ended_on_control = true;
        } else {
            self.response_has_non_reasoning = true;
            self.tail_role = Some(PrefixTailRole::Assistant);
            self.tail_has_reasoning = self.response_has_reasoning;
            self.ended_on_control = false;
        }
        Ok(())
    }

    fn visit_tool_call(&mut self, call: &'a ToolCallId) -> Result<(), PreservedPrefixError> {
        if self.uses_response_groups && !self.active_response {
            return Err(PreservedPrefixError::ToolOutsideResponseGroup);
        }
        self.ensure_not_interrupting_results()?;
        if !self.seen_calls.insert(call) {
            return Err(PreservedPrefixError::DuplicateToolCall);
        }
        self.pending.insert(call);
        self.response_has_non_reasoning = true;
        self.tail_role = Some(PrefixTailRole::Assistant);
        self.tail_has_reasoning = self.response_has_reasoning;
        self.ended_on_control = false;
        Ok(())
    }

    fn visit_tool_output(&mut self, call: &'a ToolCallId) -> Result<(), PreservedPrefixError> {
        if self.uses_response_groups && !self.active_response {
            return Err(PreservedPrefixError::ToolOutsideResponseGroup);
        }
        if !self.pending.remove(call) {
            return Err(PreservedPrefixError::OrphanToolResult);
        }
        self.results_started = true;
        self.tail_role = Some(PrefixTailRole::ToolResult);
        self.tail_has_reasoning = false;
        self.ended_on_control = false;
        Ok(())
    }

    fn visit(
        &mut self,
        item: &'a CodexInputItem,
        target: Option<&CompactionTarget>,
    ) -> Result<(), PreservedPrefixError> {
        match item {
            CodexInputItem::CompactionTrigger => {
                return Err(PreservedPrefixError::ContainsCompactionTrigger);
            }
            CodexInputItem::AssistantResponseStart => {
                self.close_response()?;
                self.active_response = true;
                self.ended_on_control = true;
            }
            CodexInputItem::UserTurnStart => {
                self.close_response()?;
                self.ended_on_control = true;
            }
            CodexInputItem::EffortUpdate(value) => {
                self.close_response()?;
                if let Some(target) = target {
                    let valid = match target.family() {
                        ProtocolFamily::ChatGptCodex => true,
                        ProtocolFamily::AnthropicMessages | ProtocolFamily::VertexAnthropic => {
                            value.native()
                        }
                        _ => false,
                    };
                    if !valid {
                        return Err(PreservedPrefixError::IncompatibleEffortUpdate);
                    }
                }
                self.ended_on_control = true;
            }
            CodexInputItem::CompatibleReasoning(_) => {
                if let Some(target) = target {
                    if !matches!(
                        target.family(),
                        ProtocolFamily::OpenAiCompatible | ProtocolFamily::WatsonxChat
                    ) {
                        return Err(PreservedPrefixError::IncompatibleCompatibleReasoning);
                    }
                }
                if self.uses_response_groups && !self.active_response {
                    return Err(PreservedPrefixError::ToolOutsideResponseGroup);
                }
                if self.results_started {
                    return Err(PreservedPrefixError::ToolResultInterrupted);
                }
                self.response_has_reasoning = true;
                self.tail_has_reasoning = true;
                self.ended_on_control = true;
            }
            CodexInputItem::ProviderReplay(replay) => self.visit_replay(replay, target)?,
            CodexInputItem::ToolCall { call, .. } | CodexInputItem::TextToolCall { call, .. } => {
                self.visit_tool_call(call)?;
            }
            CodexInputItem::ToolOutput { call, .. }
            | CodexInputItem::ImageToolOutput { call, .. } => {
                self.visit_tool_output(call)?;
            }
            CodexInputItem::Message(message) if message.role == MessageRole::Assistant => {
                self.ensure_not_interrupting_results()?;
                if self.uses_response_groups && !self.active_response {
                    self.close_response()?;
                }
                self.response_has_non_reasoning = true;
                self.tail_role = Some(PrefixTailRole::Assistant);
                self.tail_has_reasoning = self.response_has_reasoning;
                self.ended_on_control = false;
            }
            CodexInputItem::Message(message) if message.role == MessageRole::User => {
                self.close_response()?;
                self.has_user_input = true;
                self.tail_role = Some(PrefixTailRole::User);
                self.tail_has_reasoning = false;
                self.ended_on_control = false;
            }
            CodexInputItem::ImageUser { .. } => {
                self.close_response()?;
                self.has_user_input = true;
                self.tail_role = Some(PrefixTailRole::User);
                self.tail_has_reasoning = false;
                self.ended_on_control = false;
            }
            CodexInputItem::Message(_) => {
                self.close_response()?;
                self.ended_on_control = true;
            }
        }
        Ok(())
    }
}

/// Validate that `items` forms a clean contiguous leading prefix `[0..prefix_end)`
/// safe to preserve verbatim across compaction for `target` (when known).
pub fn validate_preserved_prefix(
    items: &[CodexInputItem],
    target: Option<&CompactionTarget>,
) -> Result<PreservedPrefixSummary, PreservedPrefixError> {
    if items.is_empty() {
        return Err(PreservedPrefixError::Empty);
    }
    let mut scan = PrefixScan {
        uses_response_groups: items.iter().any(|item| {
            matches!(
                item,
                CodexInputItem::AssistantResponseStart | CodexInputItem::CompatibleReasoning(_)
            )
        }),
        ..PrefixScan::default()
    };
    for item in items {
        scan.visit(item, target)?;
    }
    if scan.ended_on_control {
        return Err(PreservedPrefixError::DanglingControlItem);
    }
    scan.close_response()?;
    let tail_role = scan
        .tail_role
        .ok_or(PreservedPrefixError::MissingConversationTurn)?;
    Ok(PreservedPrefixSummary {
        item_count: items.len(),
        has_user_input: scan.has_user_input,
        has_completed_exchange: scan.has_completed_exchange,
        tail_role,
        tail_has_reasoning: scan.tail_has_reasoning,
    })
}

/// Whether appending a compaction boundary item of role `next_role` immediately
/// after `summary` keeps the preserved prefix's final wire message unmerged and
/// respects role alternation on `family`.
pub fn validate_preserved_prefix_join(
    family: ProtocolFamily,
    summary: &PreservedPrefixSummary,
    next_role: MessageRole,
) -> bool {
    match family {
        ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex => true,
        ProtocolFamily::AnthropicMessages
        | ProtocolFamily::VertexAnthropic
        | ProtocolFamily::BedrockConverse
        | ProtocolFamily::GoogleGemini
        | ProtocolFamily::VertexGemini => !matches!(
            (summary.tail_role, next_role),
            (PrefixTailRole::Assistant, MessageRole::Assistant)
                | (
                    PrefixTailRole::User | PrefixTailRole::ToolResult,
                    MessageRole::User
                )
        ),
        ProtocolFamily::OpenAiCompatible
        | ProtocolFamily::WatsonxChat
        | ProtocolFamily::CohereChat => !matches!(
            (summary.tail_role, next_role),
            (PrefixTailRole::Assistant, MessageRole::Assistant)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::{compaction_state, reasoning_state, thinking_state, ReplayBinding};
    use crate::{AnthropicInstructionMode, CodexToolText, EffortPolicy, InputMessage, ToolName};
    use grapt_types::{
        AccountId, BaseModelId, CredentialVersion, EventSeq, ModelCatalog, ModelCatalogRecord,
        ModelCatalogVersion, ModelFamilyId, ModelId, ModelRegistry, ModelRouteId, PolicyVersion,
        ProviderId, RoutingRequest,
    };

    fn msg(role: MessageRole, content: &str) -> CodexInputItem {
        CodexInputItem::Message(InputMessage {
            role,
            content: content.to_owned(),
        })
    }

    fn call(id: &str) -> Result<CodexInputItem, String> {
        Ok(CodexInputItem::ToolCall {
            call: ToolCallId::new(id).ok_or("call id")?,
            tool: ToolName::new("read").ok_or("tool")?,
            arguments: CodexToolText::try_new("{\"path\":\"a.rs\"}".into())
                .map_err(|e| e.to_string())?,
        })
    }

    fn output(id: &str) -> Result<CodexInputItem, String> {
        Ok(CodexInputItem::ToolOutput {
            call: ToolCallId::new(id).ok_or("call id")?,
            output: CodexToolText::try_new("ok".into()).map_err(|e| e.to_string())?,
            is_error: false,
        })
    }

    fn target(
        provider: &str,
        model: &str,
        family: ProtocolFamily,
    ) -> Result<CompactionTarget, String> {
        let p = ProviderId::new(provider).ok_or("provider")?;
        let m = ModelId::new(model).ok_or("model")?;
        let catalog = ModelCatalog::load(
            ModelCatalogVersion::new("v1").ok_or("ver")?,
            vec![ModelCatalogRecord::new(
                p.clone(),
                m.clone(),
                BaseModelId::new(model).ok_or("base")?,
                ModelFamilyId::new(provider).ok_or("fam")?,
                None,
            )],
        )
        .ok_or("catalog")?;
        let resolved = ModelRegistry::install(catalog)
            .issue(
                &p,
                &m,
                None,
                RoutingRequest {
                    route: ModelRouteId::new("r1").ok_or("r")?,
                    account: AccountId::new("a1").ok_or("a")?,
                    credential_version: CredentialVersion::new("c1").ok_or("c")?,
                    policy: PolicyVersion::new("p1").ok_or("p")?,
                },
            )
            .map_err(|e| format!("{e:?}"))?;
        Ok(CompactionTarget::of(&resolved, family).with_effort_policy(EffortPolicy::default()))
    }

    #[test]
    fn validates_clean_boundaries_and_rejects_dangling_or_control_tails() -> Result<(), String> {
        let clean_text = vec![
            msg(MessageRole::User, "objective"),
            CodexInputItem::AssistantResponseStart,
            msg(MessageRole::Assistant, "done"),
        ];
        let summary = validate_preserved_prefix(&clean_text, None).map_err(|e| e.to_string())?;
        assert!(summary.has_user_input && summary.has_completed_exchange);
        assert_eq!(summary.tail_role, PrefixTailRole::Assistant);

        let clean_tool = vec![
            msg(MessageRole::User, "objective"),
            CodexInputItem::AssistantResponseStart,
            call("call_1")?,
            output("call_1")?,
        ];
        let tool_sum = validate_preserved_prefix(&clean_tool, None).map_err(|e| e.to_string())?;
        assert!(tool_sum.has_completed_exchange);
        assert_eq!(tool_sum.tail_role, PrefixTailRole::ToolResult);

        let dangling = vec![
            msg(MessageRole::User, "objective"),
            CodexInputItem::AssistantResponseStart,
            call("call_1")?,
        ];
        assert_eq!(
            validate_preserved_prefix(&dangling, None),
            Err(PreservedPrefixError::IncompleteToolGroup)
        );
        let orphan = vec![
            msg(MessageRole::User, "objective"),
            CodexInputItem::AssistantResponseStart,
            output("call_missing")?,
        ];
        assert_eq!(
            validate_preserved_prefix(&orphan, None),
            Err(PreservedPrefixError::OrphanToolResult)
        );
        let trailing_marker = vec![
            msg(MessageRole::User, "objective"),
            CodexInputItem::AssistantResponseStart,
        ];
        assert_eq!(
            validate_preserved_prefix(&trailing_marker, None),
            Err(PreservedPrefixError::DanglingControlItem)
        );
        assert_eq!(
            validate_preserved_prefix(&[CodexInputItem::CompactionTrigger], None),
            Err(PreservedPrefixError::ContainsCompactionTrigger)
        );
        Ok(())
    }

    #[test]
    fn preserves_signed_thinking_and_enforces_protocol_replay_and_join_rules() -> Result<(), String>
    {
        let binding = ReplayBinding::fixture();
        let anthropic_target = target(
            "anthropic",
            "claude-live",
            ProtocolFamily::AnthropicMessages,
        )?;
        let openai_target = target("openai", "gpt-5-codex", ProtocolFamily::OpenAiResponses)?;

        let a_state = thinking_state(
            "plan".into(),
            "sig_1".into(),
            &binding,
            AnthropicInstructionMode::Epochs,
        )?;
        let a_replay = ProviderReplay::restore(
            anthropic_target.model().provider().clone(),
            anthropic_target.model().model().clone(),
            None,
            std::str::from_utf8(a_state.capture_bytes().ok_or("bytes")?)
                .map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        // Preserved prefix keeps signed thinking valid for seq < preserved_prefix_until.
        assert!(
            !a_replay.can_replay_after_prefix_rewrite(EventSeq::new(4), Some(EventSeq::new(20)))
        );
        assert!(a_replay.can_replay_after_prefix_rewrite_preserving(
            EventSeq::new(4),
            Some(EventSeq::new(20)),
            Some(EventSeq::new(10)),
        ));
        assert!(!a_replay.can_replay_after_prefix_rewrite_preserving(
            EventSeq::new(10),
            Some(EventSeq::new(20)),
            Some(EventSeq::new(10)),
        ));
        assert!(a_replay.can_replay_after_prefix_rewrite_preserving(
            EventSeq::new(21),
            Some(EventSeq::new(20)),
            Some(EventSeq::new(10)),
        ));

        // Thinking-only response is rejected; thinking + text passes on Anthropic and fails on OpenAI.
        let bare_thinking = vec![
            msg(MessageRole::User, "hi"),
            CodexInputItem::AssistantResponseStart,
            CodexInputItem::ProviderReplay(a_replay.clone()),
        ];
        assert_eq!(
            validate_preserved_prefix(&bare_thinking, Some(&anthropic_target)),
            Err(PreservedPrefixError::DanglingControlItem)
        );
        let good_anthropic = vec![
            msg(MessageRole::User, "hi"),
            CodexInputItem::AssistantResponseStart,
            CodexInputItem::ProviderReplay(a_replay),
            msg(MessageRole::Assistant, "ok"),
        ];
        let a_summary = validate_preserved_prefix(&good_anthropic, Some(&anthropic_target))
            .map_err(|e| e.to_string())?;
        assert!(a_summary.tail_has_reasoning);
        assert_eq!(
            validate_preserved_prefix(&good_anthropic, Some(&openai_target)),
            Err(PreservedPrefixError::IncompatibleReplayTarget)
        );

        // Bedrock thinking, OpenAI reasoning, and Gemini parts validate on their matching targets.
        Ok(())
    }

    fn restore_replay(target: &CompactionTarget, raw: &str) -> Result<ProviderReplay, String> {
        ProviderReplay::restore(
            target.model().provider().clone(),
            target.model().model().clone(),
            None,
            raw,
        )
        .map_err(|e| e.to_string())
    }

    #[test]
    fn validates_bedrock_openai_gemini_replays_and_protocol_joins() -> Result<(), String> {
        let binding = ReplayBinding::fixture();
        let openai = target("openai", "gpt-5-codex", ProtocolFamily::OpenAiResponses)?;
        let bedrock = target("bedrock", "claude-bedrock", ProtocolFamily::BedrockConverse)?;
        let gemini = target("google", "gemini-2.5", ProtocolFamily::GoogleGemini)?;

        let b_raw = serde_json::json!({"kind":"bedrock-reasoning-v1",
            "item":{"reasoningText":{"text":"plan","signature":"bsig"}},
            "binding": vec![0u8; 32]})
        .to_string();
        let b_replay = restore_replay(&bedrock, &b_raw)?;
        assert!(b_replay.can_replay_after_prefix_rewrite_preserving(
            EventSeq::new(3),
            Some(EventSeq::new(15)),
            Some(EventSeq::new(8)),
        ));
        let wrap = |replay| {
            vec![
                msg(MessageRole::User, "hi"),
                CodexInputItem::AssistantResponseStart,
                CodexInputItem::ProviderReplay(replay),
                msg(MessageRole::Assistant, "ok"),
            ]
        };
        let b_summary = validate_preserved_prefix(&wrap(b_replay), Some(&bedrock))
            .map_err(|e| e.to_string())?;

        let r_state = reasoning_state(
            &serde_json::json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"enc"}),
            &binding,
        )
        .ok_or("reasoning")?;
        let r_replay = restore_replay(
            &openai,
            std::str::from_utf8(r_state.capture_bytes().ok_or("bytes")?)
                .map_err(|e| e.to_string())?,
        )?;
        assert!(validate_preserved_prefix(&wrap(r_replay), Some(&openai)).is_ok());

        let g_raw = serde_json::json!({"kind":"gemini-part-v1",
            "item":{"text":"thought","thought":true,"thoughtSignature":"gsig"},
            "binding": vec![0u8; 32]})
        .to_string();
        let g_replay = restore_replay(&gemini, &g_raw)?;
        assert!(validate_preserved_prefix(&wrap(g_replay), Some(&gemini)).is_ok());

        let c_state = compaction_state(
            &serde_json::json!({"type":"compaction","id":"cmp_1","encrypted_content":"enc"}),
            &binding,
        );
        let c_replay = restore_replay(
            &openai,
            std::str::from_utf8(c_state.capture_bytes().ok_or("bytes")?)
                .map_err(|e| e.to_string())?,
        )?;
        assert_eq!(
            validate_preserved_prefix(&[CodexInputItem::ProviderReplay(c_replay)], Some(&openai)),
            Err(PreservedPrefixError::ContainsCompactionReplay)
        );
        assert!(validate_preserved_prefix_join(
            ProtocolFamily::AnthropicMessages,
            &b_summary,
            MessageRole::User,
        ));
        assert!(!validate_preserved_prefix_join(
            ProtocolFamily::AnthropicMessages,
            &b_summary,
            MessageRole::Assistant,
        ));
        assert!(validate_preserved_prefix_join(
            ProtocolFamily::OpenAiResponses,
            &b_summary,
            MessageRole::Assistant,
        ));
        Ok(())
    }
}
