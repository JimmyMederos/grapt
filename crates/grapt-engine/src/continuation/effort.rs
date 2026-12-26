// Copyright 2025 OpenAI. Apache-2.0.
// Modified by Grapt: read existing durable AssistantSelection facts; no new event owner.
//! Reconstruct generation controls before complete originating input turns.
use grapt_provider::{CodexInputItem, CompactionTarget, ReasoningEffort};
use std::collections::BTreeMap;

pub fn updates(
    users: &[grapt_session::inbox::PromotedMessage],
    messages: &[grapt_session::history::AssistantMessage],
    ceiling: u64,
    target: Option<&CompactionTarget>,
) -> BTreeMap<u64, ReasoningEffort> {
    let Some(target) = target.filter(|target| target.effort_policy().updates()) else {
        return BTreeMap::new();
    };
    let policy = target.effort_policy();
    let Some(current) = policy.resolve(target.model().variant()) else {
        return BTreeMap::new();
    };
    let mut result = BTreeMap::new();
    let mut established = None;
    for (index, user) in users.iter().enumerate() {
        let until = users.get(index + 1).map_or(ceiling, |next| next.seq);
        let is_current = index + 1 == users.len();
        let mut turn_messages = messages
            .iter()
            .filter(|message| message.opened_at_seq > user.seq && message.opened_at_seq < until)
            .peekable();
        if turn_messages.peek().is_none() {
            if is_current {
                if established != Some(current) {
                    result.insert(user.seq, current);
                    established = Some(current);
                }
            } else {
                // An abandoned earlier input starts a new prefix regime; never
                // invent a historical default.
                result.clear();
                established = None;
            }
            continue;
        }
        let mut first = true;
        let mut broken = false;
        for message in turn_messages {
            let effort = message.selection.as_ref().and_then(|selection| {
                (selection.provider() == target.model().provider()
                    && selection.model() == target.model().model())
                // Known discovery defaults are resolved by the existing target
                // issuer and recorded as variants. An absent historical variant
                // has no known value; today's default cannot supply yesterday's.
                .then(|| {
                    selection
                        .variant()
                        .and_then(|variant| ReasoningEffort::parse(variant.as_str()))
                })
                .flatten()
            });
            let Some(effort) = effort else {
                broken = true;
                break;
            };
            if established != Some(effort) {
                let seq = if first {
                    user.seq
                } else {
                    response_seq(message)
                };
                result.insert(seq, effort);
                established = Some(effort);
            }
            first = false;
        }
        if broken {
            // A different model or unknown selection starts a new prefix
            // regime; never invent a historical default.
            if is_current {
                return BTreeMap::new();
            }
            result.clear();
            established = None;
            continue;
        }
        if is_current && established != Some(current) {
            // Mid-turn effort change: keep earlier transmitted EffortUpdates
            // immutable in place and append only the new delta at the tail.
            result.insert(ceiling, current);
            established = Some(current);
        }
    }
    result
}

fn response_seq(message: &grapt_session::history::AssistantMessage) -> u64 {
    if message.attempt == message.usage_attempt {
        message.opened_at_seq
    } else {
        message
            .content
            .as_ref()
            .into_iter()
            .flat_map(|content| content.items())
            .filter_map(|held| held.committed.as_ref().map(|position| position.seq))
            .min()
            .unwrap_or(message.opened_at_seq)
    }
}

/// The effort updates replay emits again beside what a compaction leaves.
/// They are positioned beside their inputs but are no durable row, so a
/// summary's retained rows never carry them. Replay recomputes them from the
/// turns that survive, where the first states the effort it runs at: that is
/// the effort the current turn runs at, the last update through its input,
/// with any update an input later in the turn makes. An update before it
/// describes a turn a compaction removes, so it is not counted again.
pub(crate) fn surviving(input: &[CodexInputItem], turn_end: usize) -> Vec<CodexInputItem> {
    let effort = |item: &&CodexInputItem| matches!(item, CodexInputItem::EffortUpdate(_));
    let (through, after) = input.split_at(turn_end.min(input.len()));
    through
        .iter()
        .rev()
        .find(effort)
        .into_iter()
        .chain(after.iter().filter(effort))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_provider::{EffortMode, EffortPolicy, ProtocolFamily};
    use grapt_session::history::AssistantMessage;
    use grapt_session::inbox::{PromotedInputKind, PromotedMessage};
    use grapt_store::event::session_message::AssistantSelection;
    use grapt_types::{
        AccountId, AgentId, BaseModelId, CredentialVersion, MessageId, ModelCatalog,
        ModelCatalogRecord, ModelCatalogVersion, ModelFamilyId, ModelId, ModelRegistry,
        ModelRouteId, ModelVariantId, PhysicalAttemptId, PolicyVersion, ProviderId, RoutingRequest,
        StepNumber,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn user(seq: u64) -> TestResult<PromotedMessage> {
        Ok(PromotedMessage {
            input: format!("msg_u_{seq}").parse()?,
            kind: PromotedInputKind::User,
            text: format!("user {seq}"),
            description: None,
            metadata: None,
            seq,
        })
    }

    fn assistant(seq: u64, variant: Option<&str>) -> TestResult<AssistantMessage> {
        let attempt = PhysicalAttemptId::new(format!("att_{seq}")).ok_or("attempt")?;
        let message: MessageId = format!("msg_a_{seq}").parse()?;
        Ok(AssistantMessage {
            selection: Some(AssistantSelection::new(
                AgentId::new("build").ok_or("agent")?,
                ProviderId::new("openai").ok_or("provider")?,
                ModelId::new("gpt-5-codex").ok_or("model")?,
                variant.and_then(ModelVariantId::new),
            )),
            message,
            attempt: attempt.clone(),
            step: StepNumber::new(1).ok_or("step")?,
            opened_at_seq: seq,
            opened: None,
            content: None,
            terminal: None,
            terminal_committed: None,
            completed_at: None,
            usage_attempt: attempt,
            usage: Vec::new(),
            updated_ms: None,
            updated: None,
        })
    }

    fn target(variant: &str) -> TestResult<CompactionTarget> {
        let provider = ProviderId::new("openai").ok_or("provider")?;
        let model_id = ModelId::new("gpt-5-codex").ok_or("model")?;
        let var = ModelVariantId::new(variant);
        let record = ModelCatalogRecord::new(
            provider.clone(),
            model_id.clone(),
            BaseModelId::new("gpt-5-codex").ok_or("base")?,
            ModelFamilyId::new("openai").ok_or("family")?,
            var.clone(),
        );
        let catalog = ModelCatalog::load(
            ModelCatalogVersion::new("test").ok_or("version")?,
            vec![record],
        )
        .ok_or("catalog")?;
        let resolved = ModelRegistry::install(catalog)
            .issue(
                &provider,
                &model_id,
                var.as_ref(),
                RoutingRequest {
                    route: ModelRouteId::new("route_test").ok_or("route")?,
                    account: AccountId::new("acct_test").ok_or("acct")?,
                    credential_version: CredentialVersion::new("v1").ok_or("cred")?,
                    policy: PolicyVersion::new("pol_test").ok_or("pol")?,
                },
            )
            .map_err(|e| format!("issue: {e:?}"))?;
        Ok(
            CompactionTarget::of(&resolved, ProtocolFamily::ChatGptCodex).with_effort_policy(
                EffortPolicy {
                    mode: EffortMode::Chronological,
                    default: Some(ReasoningEffort::Medium),
                },
            ),
        )
    }

    #[test]
    fn mid_turn_variant_change_preserves_prior_updates_and_appends_tail_delta() -> TestResult {
        let users = [user(10)?, user(20)?];
        let messages = [assistant(12, Some("medium"))?, assistant(22, Some("high"))?];
        let ceiling = 100;
        let low = target("low")?;
        // Mid-turn change from High to Low keeps prior turns verbatim and appends Low at tail.
        let mid = updates(&users, &messages, ceiling, Some(&low));
        assert_eq!(
            mid,
            BTreeMap::from([
                (10, ReasoningEffort::Medium),
                (20, ReasoningEffort::High),
                (ceiling, ReasoningEffort::Low),
            ])
        );
        // Once the next assistant response settles at Low, its opened_at_seq holds Low verbatim.
        let continued = [
            assistant(12, Some("medium"))?,
            assistant(22, Some("high"))?,
            assistant(30, Some("low"))?,
        ];
        let next = updates(&users, &continued, ceiling, Some(&low));
        assert_eq!(
            next,
            BTreeMap::from([
                (10, ReasoningEffort::Medium),
                (20, ReasoningEffort::High),
                (30, ReasoningEffort::Low),
            ])
        );
        // An unknown variant on the current turn still falls back to request-level effort.
        let unknown = [assistant(12, Some("medium"))?, assistant(22, None)?];
        assert!(updates(&users, &unknown, ceiling, Some(&low)).is_empty());
        Ok(())
    }
}
