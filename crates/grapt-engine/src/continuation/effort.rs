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
    updates_from(None, users, messages, ceiling, target)
}

/// Reconstruct effort updates strictly within a preserved leading prefix
/// `[0..until)` without current-turn tail rules, returning both the prefix's
/// effort map and its ending established effort for the post-summary tail.
pub(crate) fn updates_prefix(
    users: &[grapt_session::inbox::PromotedMessage],
    messages: &[grapt_session::history::AssistantMessage],
    until: u64,
    target: Option<&CompactionTarget>,
) -> (BTreeMap<u64, ReasoningEffort>, Option<ReasoningEffort>) {
    let Some(target) = target.filter(|target| target.effort_policy().updates()) else {
        return (BTreeMap::new(), None);
    };
    if target
        .effort_policy()
        .resolve(target.model().variant())
        .is_none()
    {
        return (BTreeMap::new(), None);
    }
    let mut result = BTreeMap::new();
    let mut established = None;
    for (index, user) in users.iter().enumerate() {
        let next_until = users.get(index + 1).map_or(until, |next| next.seq);
        let mut turn_messages = messages
            .iter()
            .filter(|message| {
                message.opened_at_seq > user.seq
                    && message.opened_at_seq < next_until
                    && message
                        .content
                        .as_ref()
                        .is_some_and(|content| !content.items().is_empty())
            })
            .peekable();
        if turn_messages.peek().is_none() {
            continue;
        }
        let mut first = true;
        let mut broken = false;
        for message in turn_messages {
            let Some(effort) = message_effort(message, target) else {
                broken = true;
                break;
            };
            if established != Some(effort) {
                let seq = if first {
                    user.seq
                } else {
                    crate::response_order::message_anchor(message).unwrap_or(message.opened_at_seq)
                };
                result.insert(seq, effort);
                established = Some(effort);
            }
            first = false;
        }
        if broken {
            result.clear();
            established = None;
        }
    }
    (result, established)
}

/// Reconstruct effort updates starting from a prior established effort (e.g.
/// after a preserved warm prefix). A broken turn clears only this segment's
/// updates and never mutates the preserved prefix's updates.
pub(crate) fn updates_from(
    initial: Option<ReasoningEffort>,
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
    let mut established = initial;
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
            let Some(effort) = message_effort(message, target) else {
                broken = true;
                break;
            };
            if established != Some(effort) {
                let seq = if first {
                    user.seq
                } else {
                    crate::response_order::message_anchor(message).unwrap_or(message.opened_at_seq)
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

fn message_effort(
    message: &grapt_session::history::AssistantMessage,
    target: &CompactionTarget,
) -> Option<ReasoningEffort> {
    message.selection.as_ref().and_then(|selection| {
        (selection.provider() == target.model().provider()
            && selection.model() == target.model().model())
        .then(|| {
            selection
                .variant()
                .and_then(|variant| ReasoningEffort::parse(variant.as_str()))
        })
        .flatten()
    })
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
pub(crate) mod tests {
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

    pub(crate) fn append_committed_assistant(
        store: &mut grapt_store::EventStore,
        session: &grapt_types::SessionId,
        writer: grapt_store::FencedWriter,
        label: &str,
        variant: Option<&str>,
        retried: bool,
        gap_before_content: bool,
    ) -> TestResult<Option<u64>> {
        use grapt_store::{AggregateId, AppendInput, Appended};
        use grapt_types::{EventId, EventVersion};
        let mut push =
            |id: &str, kind: &'static str, ver: u32, data: &serde_json::Value| -> TestResult<u64> {
                let id: EventId = id.parse()?;
                let version = EventVersion::new(ver).ok_or("ver")?;
                let (appended, pending) = store.append(
                    AppendInput {
                        id: &id,
                        aggregate: AggregateId::Session(session.clone()),
                        writer,
                        kind_name: kind,
                        version,
                        created_ms: 1,
                        data,
                    },
                    &mut [],
                )?;
                pending.discard();
                Ok(match appended {
                    Appended::Committed { seq } | Appended::Idempotent { seq } => seq,
                })
            };
        let attempt = PhysicalAttemptId::new(format!("att_{label}")).ok_or("attempt")?;
        let message: MessageId = format!("msg_a_{label}").parse()?;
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
        push(
            &format!("evt_{label}_open"),
            "session.assistant-message.opened",
            2,
            &opened,
        )?;
        let cue_seq = if gap_before_content {
            let cache = grapt_store::event::request_cache::encode(
                &grapt_store::event::request_cache::RequestCacheFact {
                    attempt: PhysicalAttemptId::new(format!("att_cue_{label}")).ok_or("cue_att")?,
                    step: StepNumber::new(1).ok_or("step")?,
                    fingerprint: None,
                },
            );
            Some(push(
                &format!("evt_{label}_cue"),
                "session.request.cache",
                1,
                &cache,
            )?)
        } else {
            None
        };
        let supplier = if retried {
            PhysicalAttemptId::new(format!("att_retry_{label}")).ok_or("retry")?
        } else {
            attempt
        };
        let block = session_message::encode_block_opened(&ContentBlockOpenedFact::new(
            supplier,
            message.clone(),
            0,
            ContentBlockKind::Text,
        ));
        push(
            &format!("evt_{label}_blk"),
            "session.content-block.opened",
            1,
            &block,
        )?;
        let artifact = ArtifactRef::new(
            ArtifactId::new(format!("art_{label}")).ok_or("art")?,
            4,
            ArtifactDigest::new("0".repeat(64)).ok_or("digest")?,
        );
        let appended = session_message::encode_appended(&ContentAppendedFact::new(
            message,
            NormalizedContentItem::new(ContentOrdinal::new(0), ContentKind::Text, artifact),
            CaptureDisposition::Complete,
        )?);
        push(
            &format!("evt_{label}_app"),
            "session.content.appended",
            1,
            &appended,
        )?;
        Ok(cue_seq)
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
        // Once the next response settles at Low (ordinary attempt), it anchors at opened_at_seq.
        let continued = [
            fold_assistant(12, Some(13), false, Some("medium"))?,
            fold_assistant(22, Some(23), false, Some("high"))?,
            fold_assistant(30, Some(34), false, Some("low"))?,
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

    fn append_cache_marker(
        store: &mut grapt_store::EventStore,
        session: &grapt_types::SessionId,
        writer: grapt_store::FencedWriter,
        id: &str,
    ) -> TestResult<u64> {
        use grapt_store::{AggregateId, AppendInput, Appended};
        let cache = grapt_store::event::request_cache::encode(
            &grapt_store::event::request_cache::RequestCacheFact {
                attempt: PhysicalAttemptId::new(format!("att_{id}")).ok_or("att")?,
                step: StepNumber::new(1).ok_or("step")?,
                fingerprint: None,
            },
        );
        let (app, pending) = store.append(
            AppendInput {
                id: &id.parse::<grapt_types::EventId>()?,
                aggregate: AggregateId::Session(session.clone()),
                writer,
                kind_name: "session.request.cache",
                version: grapt_types::EventVersion::new(1).ok_or("v")?,
                created_ms: 1,
                data: &cache,
            },
            &mut [],
        )?;
        pending.discard();
        Ok(match app {
            Appended::Committed { seq } | Appended::Idempotent { seq } => seq,
        })
    }

    #[test]
    fn retried_mid_turn_effort_update_shares_response_order_anchor_after_cue() -> TestResult {
        let mut store = grapt_store::EventStore::open_in_memory()?;
        let session: grapt_types::SessionId = "ses_eff_retry".parse()?;
        let aggregate = grapt_store::AggregateId::Session(session.clone());
        store.elect_writer(&aggregate)?;
        let writer = store.fencing_token(&aggregate)?;
        let u1 = append_cache_marker(&mut store, &session, writer, "evt_u1")?;
        append_committed_assistant(
            &mut store,
            &session,
            writer,
            "1",
            Some("medium"),
            false,
            false,
        )?;
        let u2 = append_cache_marker(&mut store, &session, writer, "evt_u2")?;
        append_committed_assistant(
            &mut store,
            &session,
            writer,
            "2",
            Some("high"),
            false,
            false,
        )?;
        let cue_seq =
            append_committed_assistant(&mut store, &session, writer, "3", Some("low"), true, true)?
                .ok_or("cue")?;
        let continued = grapt_session::history::SessionHistoryStore::over(&store)
            .fold(&session)?
            .messages()?;
        let anchor = crate::response_order::message_anchor(&continued[2]).ok_or("anchor")?;
        assert!(continued[2].opened_at_seq < cue_seq && cue_seq < anchor);
        let low = target("low")?;
        let settled = updates(&[user(u1)?, user(u2)?], &continued, 100, Some(&low));
        assert_eq!(
            settled,
            BTreeMap::from([
                (u1, ReasoningEffort::Medium),
                (u2, ReasoningEffort::High),
                (anchor, ReasoningEffort::Low),
            ])
        );
        struct NoCalls;
        impl crate::response_order::CallPositions for NoCalls {
            fn sequence(&self, _: &grapt_types::ToolCallId) -> Option<grapt_types::EventSeq> {
                None
            }
        }
        let msg = |role, content: &str| {
            CodexInputItem::Message(grapt_provider::InputMessage {
                role,
                content: content.to_owned(),
            })
        };
        let cseq = |m: &AssistantMessage| -> TestResult<u64> {
            Ok(m.content
                .as_ref()
                .and_then(|c| c.items().first())
                .and_then(|h| h.committed.as_ref())
                .ok_or("committed")?
                .seq)
        };
        let rows = vec![
            (u1, msg(grapt_provider::MessageRole::User, "u1")),
            (
                cseq(&continued[0])?,
                msg(grapt_provider::MessageRole::Assistant, "r1"),
            ),
            (u2, msg(grapt_provider::MessageRole::User, "u2")),
            (
                cseq(&continued[1])?,
                msg(grapt_provider::MessageRole::Assistant, "r2"),
            ),
            (
                cue_seq,
                msg(grapt_provider::MessageRole::User, "retry cue/mail"),
            ),
            (
                anchor,
                msg(grapt_provider::MessageRole::Assistant, "retry reply"),
            ),
        ];
        let order = crate::response_order::ResponseOrder::prepare(
            &rows,
            &continued,
            &NoCalls,
            &BTreeMap::new(),
        )?;
        let emitted = order.emit_positioned(rows, &settled);
        let pos = |text: &str| {
            emitted
                .iter()
                .position(|(_, i)| matches!(i, CodexInputItem::Message(m) if m.content == text))
        };
        let eff_pos = emitted
            .iter()
            .rposition(|(_, i)| matches!(i, CodexInputItem::EffortUpdate(ReasoningEffort::Low)));
        assert!(pos("retry cue/mail") < eff_pos && eff_pos < pos("retry reply"));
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

    #[test]
    fn preserved_prefix_and_tail_efforts_isolate_broken_regimes() -> TestResult {
        let high = target("high")?;
        let (prefix_efforts, established) = updates_prefix(
            &[user(10)?],
            &[fold_assistant(12, Some(13), false, Some("medium"))?],
            20,
            Some(&high),
        );
        assert_eq!(
            prefix_efforts,
            BTreeMap::from([(10, ReasoningEffort::Medium)])
        );
        assert_eq!(established, Some(ReasoningEffort::Medium));
        // A broken tail turn clears only tail efforts, never mutating prefix_efforts.
        let tail = updates_from(
            established,
            &[user(30)?, user(40)?],
            &[fold_assistant(32, Some(33), false, None)?],
            100,
            Some(&high),
        );
        assert_eq!(tail, BTreeMap::from([(40, ReasoningEffort::High)]));
        Ok(())
    }
}
