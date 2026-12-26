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
            .filter(|message| {
                message.opened_at_seq > user.seq
                    && message.opened_at_seq < until
                    && message
                        .content
                        .as_ref()
                        .is_some_and(|content| !content.items().is_empty())
            })
            .peekable();
        if turn_messages.peek().is_none() {
            if is_current && established != Some(current) {
                result.insert(user.seq, current);
                established = Some(current);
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
                    message.opened_at_seq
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
    use grapt_session::history::{AssistantMessage, HistoryRow, MessageHistory};
    use grapt_session::inbox::{PromotedInputKind, PromotedMessage};
    use grapt_store::event::session_message::{
        self, AssistantMessageOpenedFact, AssistantSelection, ContentAppendedFact,
        ContentBlockKind, ContentBlockOpenedFact,
    };
    use grapt_types::{
        AccountId, AgentId, ArtifactDigest, ArtifactId, ArtifactRef, BaseModelId,
        CaptureDisposition, ContentKind, ContentOrdinal, CredentialVersion, MessageId,
        ModelCatalog, ModelCatalogRecord, ModelCatalogVersion, ModelFamilyId, ModelId,
        ModelRegistry, ModelRouteId, ModelVariantId, NormalizedContentItem, PhysicalAttemptId,
        PolicyVersion, ProviderId, RoutingRequest, StepNumber,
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

    fn fold_assistant(
        opened_seq: u64,
        content_seq: Option<u64>,
        retried: bool,
        variant: Option<&str>,
    ) -> TestResult<AssistantMessage> {
        let mut fold = MessageHistory::default();
        let attempt = PhysicalAttemptId::new(format!("att_{opened_seq}")).ok_or("attempt")?;
        let message: MessageId = format!("msg_a_{opened_seq}").parse()?;
        let selection = AssistantSelection::new(
            AgentId::new("build").ok_or("agent")?,
            ProviderId::new("openai").ok_or("provider")?,
            ModelId::new("gpt-5-codex").ok_or("model")?,
            variant.and_then(ModelVariantId::new),
        );
        let opened = session_message::encode_opened(
            &AssistantMessageOpenedFact::new(
                attempt.clone(),
                StepNumber::new(1).ok_or("step")?,
                message.clone(),
            )
            .with_selection(selection),
        );
        fold.apply(HistoryRow {
            seq: opened_seq,
            kind_name: "session.assistant-message.opened",
            kind_version: 2,
            data: &opened,
        })?;
        if let Some(cseq) = content_seq {
            let supplier = if retried {
                PhysicalAttemptId::new(format!("att_retry_{cseq}")).ok_or("retry")?
            } else {
                attempt
            };
            let block = session_message::encode_block_opened(&ContentBlockOpenedFact::new(
                supplier,
                message.clone(),
                0,
                ContentBlockKind::Text,
            ));
            fold.apply(HistoryRow {
                seq: cseq,
                kind_name: "session.content-block.opened",
                kind_version: 1,
                data: &block,
            })?;
            let artifact = ArtifactRef::new(
                ArtifactId::new(format!("art_{cseq}")).ok_or("art")?,
                4,
                ArtifactDigest::new("0".repeat(64)).ok_or("digest")?,
            );
            let appended = session_message::encode_appended(&ContentAppendedFact::new(
                message,
                NormalizedContentItem::new(ContentOrdinal::new(0), ContentKind::Text, artifact),
                CaptureDisposition::Complete,
            )?);
            fold.apply(HistoryRow {
                seq: cseq + 1,
                kind_name: "session.content.appended",
                kind_version: 1,
                data: &appended,
            })?;
        }
        fold.messages()?
            .into_iter()
            .next()
            .ok_or_else(|| "missing message".into())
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
        let messages = [
            fold_assistant(12, Some(13), false, Some("medium"))?,
            fold_assistant(22, Some(23), false, Some("high"))?,
        ];
        let ceiling = 100;
        let low = target("low")?;
        let mid = updates(&users, &messages, ceiling, Some(&low));
        assert_eq!(
            mid,
            BTreeMap::from([
                (10, ReasoningEffort::Medium),
                (20, ReasoningEffort::High),
                (ceiling, ReasoningEffort::Low),
            ])
        );
        // Once the next response settles at Low (even via pre-visibility retry), it anchors at opened_at_seq (30).
        let continued = [
            fold_assistant(12, Some(13), false, Some("medium"))?,
            fold_assistant(22, Some(23), false, Some("high"))?,
            fold_assistant(30, Some(35), true, Some("low"))?,
        ];
        assert_eq!(
            updates(&users, &continued, ceiling, Some(&low)),
            BTreeMap::from([
                (10, ReasoningEffort::Medium),
                (20, ReasoningEffort::High),
                (30, ReasoningEffort::Low),
            ])
        );
        // An unknown variant on the current turn still falls back to request-level effort.
        let unknown = [
            fold_assistant(12, Some(13), false, Some("medium"))?,
            fold_assistant(22, Some(23), false, None)?,
        ];
        assert!(updates(&users, &unknown, ceiling, Some(&low)).is_empty());
        Ok(())
    }

    #[test]
    fn unanswered_steers_and_contentless_failures_never_break_or_duplicate_effort_prefix(
    ) -> TestResult {
        let high = target("high")?;
        let low = target("low")?;
        // Two steers promoted together: unanswered non-current user(20) keeps user(10) baseline.
        let steered = [user(10)?, user(20)?, user(21)?];
        let msgs = [fold_assistant(12, Some(13), false, Some("medium"))?];
        assert_eq!(
            updates(&steered, &msgs, 100, Some(&high)),
            BTreeMap::from([(10, ReasoningEffort::Medium), (21, ReasoningEffort::High)])
        );
        // Failed contentless first step on High followed by retry on Low emits only Low at user(10).
        let failed_first = [fold_assistant(12, None, false, Some("high"))?];
        assert_eq!(
            updates(&[user(10)?], &failed_first, 100, Some(&low)),
            BTreeMap::from([(10, ReasoningEffort::Low)])
        );
        // Failed contentless mid-turn step on Low followed by High emits no phantom Low->High controls.
        let failed_mid = [
            fold_assistant(12, Some(13), false, Some("high"))?,
            fold_assistant(15, None, false, Some("low"))?,
        ];
        assert_eq!(
            updates(&[user(10)?], &failed_mid, 100, Some(&high)),
            BTreeMap::from([(10, ReasoningEffort::High)])
        );
        Ok(())
    }
}
