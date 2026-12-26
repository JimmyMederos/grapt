//! Compare the indexes with the original row-first search on committed
//! history, including rows removed by compaction and record conversion.
use super::*;
use crate::continuation::rows::StoredCall;
use grapt_provider::{CodexToolText, InputMessage, ReasoningEffort};

fn scan(
    rows: &[(u64, CodexInputItem)],
    messages: &[AssistantMessage],
    calls: &[StoredCall],
    recorded: &BTreeMap<u64, u64>,
) -> Result<ResponseOrder, OrderError> {
    let mut order = ResponseOrder::default();
    for (seq, item) in rows {
        let record = recorded.get(seq);
        if record.is_none()
            && matches!(item, CodexInputItem::Message(m) if m.role != MessageRole::Assistant)
        {
            continue;
        }
        let output = match item {
            CodexInputItem::ToolOutput { call, .. }
            | CodexInputItem::ImageToolOutput { call, .. } => Some(call),
            _ => None,
        };
        let content = match output {
            Some(call) => calls
                .sequence(call)
                .ok_or(OrderError::OrphanResult)?
                .value(),
            None => record.copied().unwrap_or(*seq),
        };
        let (message, held) = messages
            .iter()
            .find_map(|message| {
                message.content.as_ref()?.items().iter().find_map(|held| {
                    (held.committed.as_ref()?.seq == content).then_some((message, held))
                })
            })
            .ok_or(OrderError::Unpositioned)?;
        order.positions.insert(
            *seq,
            Position {
                response: message_anchor(message).ok_or(OrderError::RetryWithoutContent)?,
                result: output.is_some() || record.is_some(),
                recorded: record.is_some(),
                ordinal: held.item.ordinal().value(),
                committed: *seq,
            },
        );
    }
    Ok(order)
}

fn history() -> Result<Vec<AssistantMessage>, Box<dyn std::error::Error>> {
    let mut store = grapt_store::EventStore::open_in_memory()?;
    let session = "ses_order".parse::<grapt_types::SessionId>()?;
    let aggregate = grapt_store::AggregateId::Session(session.clone());
    store.elect_writer(&aggregate)?;
    let writer = store.fencing_token(&aggregate)?;
    for n in 0..3 {
        crate::continuation::effort::tests::append_committed_assistant(
            &mut store,
            &session,
            writer,
            &n.to_string(),
            None,
            n == 1,
            true,
        )?;
    }
    let mut messages = grapt_session::SessionHistoryStore::over(&store)
        .fold(&session)?
        .messages()?;
    let mut duplicate = messages[0].clone();
    duplicate.opened_at_seq = 88;
    messages.push(duplicate);
    Ok(messages)
}

#[test]
fn indexed_order_matches_scan_across_projected_subsets() -> Result<(), Box<dyn std::error::Error>> {
    let messages = history()?;
    let mut seqs = Vec::new();
    for message in &messages {
        seqs.push(
            message.content.as_ref().ok_or("content")?.items()[0]
                .committed
                .as_ref()
                .ok_or("commit")?
                .seq,
        );
    }
    let text = CodexToolText::try_new("output".to_owned())?;
    let call = ToolCallId::new("call_test").ok_or("call")?;
    let calls = [seqs[0], seqs[1]].map(|seq| StoredCall {
        seq,
        identity_seq: None,
        message: messages[0].message.clone(),
        call: call.clone(),
        tool: None,
        permission_tool: None,
        arguments: text.clone(),
        execution: grapt_types::ToolExecution::Local,
        image_read: None,
    });
    let message = |role| {
        CodexInputItem::Message(InputMessage {
            role,
            content: "notice".into(),
        })
    };
    let candidates = [
        (
            80,
            CodexInputItem::ToolOutput {
                call,
                output: text.clone(),
                is_error: true,
            },
        ),
        (seqs[2], message(MessageRole::Assistant)),
        (seqs[1], CodexInputItem::CompatibleReasoning(text)),
        (90, message(MessageRole::User)),
        (seqs[0], message(MessageRole::Assistant)),
        (70, message(MessageRole::User)),
        (80, message(MessageRole::Assistant)),
    ];
    let recorded = BTreeMap::from([(90, seqs[1]), (80, seqs[2])]);
    let efforts = BTreeMap::from([(seqs[1], ReasoningEffort::Low)]);
    for mask in 0..256 {
        let rows: Vec<_> = candidates
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, row)| row.clone())
            .collect();
        let calls = if mask & 128 != 0 { &calls[..] } else { &[] };
        let expected = scan(&rows, &messages, calls, &recorded);
        let actual = ResponseOrder::prepare(&rows, &messages, &calls, &recorded);
        match (expected, actual) {
            (Err(left), Err(right)) => assert_eq!(left, right),
            (Ok(mut left), Ok(mut right)) => {
                assert_eq!(left.positions, right.positions);
                assert_eq!(
                    left.take_stranded_reasoning(&rows),
                    right.take_stranded_reasoning(&rows)
                );
                let boundaries: BTreeSet<_> = left
                    .positions
                    .values()
                    .filter(|pos| !pos.result)
                    .map(|pos| pos.response)
                    .collect();
                assert_eq!(right.boundaries(), boundaries.len());
                for message in &messages {
                    assert_eq!(
                        right.contains_message(message),
                        left.positions
                            .values()
                            .any(|pos| Some(pos.response) == message_anchor(message))
                    );
                }
                assert_eq!(
                    left.emit_positioned(rows.clone(), &efforts),
                    right.emit_positioned(rows, &efforts)
                );
            }
            mismatch => return Err(format!("subset {mask}: {mismatch:?}").into()),
        }
    }
    Ok(())
}
