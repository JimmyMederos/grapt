use super::*;
#[test]
fn typed_updates_preserve_the_prior_input_prefix_and_refuse_duplicate_positions(
) -> Result<(), String> {
    let fixture = Fixture::new("instruction-epoch")?;
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &fixture.input,
        "inspect",
    )?;
    let continuation = fixture.continuation(fixture.input.clone())?;
    let baseline = continuation.request_input("inspect", false)?;
    let update = grapt_session::instruction::InstructionUpdate {
        seq: grapt_types::EventSeq::new(2),
        changes: vec![grapt_session::instruction::InstructionChange::Value(
            grapt_session::instruction::ResolvedInstruction {
                key: grapt_types::InstructionKey::new("project/agents").ok_or("instruction key")?,
                value: "updated project rule".into(),
            },
        )],
    };
    let (changed, _, _) =
        continuation.request_with_instructions("inspect", false, std::slice::from_ref(&update))?;
    assert_eq!(changed.len(), baseline.len() + 1);
    for (old, new) in baseline.iter().zip(&changed) {
        match (old, new) {
            (CodexInputItem::Message(old), CodexInputItem::Message(new)) => {
                assert_eq!(old.role, new.role);
                assert_eq!(old.content, new.content);
            }
            _ => return Err("unexpected fixture input".into()),
        }
    }
    assert!(
        matches!(changed.last(), Some(CodexInputItem::Message(message)) if message.role == MessageRole::System && message.content.contains("updated project rule"))
    );
    assert!(
        continuation
            .request_with_instructions("inspect", false, &[update.clone(), update])
            .is_err(),
        "duplicate instruction coordinates must be refused"
    );
    // One update's instructions and runtime facts share its position, in that
    // order; the same update twice does not.
    let text = |role| {
        CodexInputItem::Message(InputMessage {
            role,
            content: "one update".into(),
        })
    };
    let (rules, facts) = (text(MessageRole::System), text(MessageRole::RuntimeContext));
    let at = |items: &[&CodexInputItem]| {
        let seq = grapt_types::EventSeq::new(2);
        let updates: Vec<_> = items.iter().map(|item| (seq, (*item).clone())).collect();
        continuation.request_with_rendered("inspect", false, updates)
    };
    let (mixed, _, _) = at(&[&rules, &facts])?;
    assert_eq!(mixed[..baseline.len()], baseline);
    assert_eq!(mixed[baseline.len()..], [rules.clone(), facts.clone()]);
    for repeated in [
        &[&rules, &facts, &rules, &facts][..],
        &[&facts, &facts],
        &[&facts, &rules],
    ] {
        assert!(at(repeated).is_err(), "{repeated:?}");
    }
    let next: MessageId = "msg_epoch_next"
        .parse()
        .map_err(|error| format!("{error}"))?;
    promote_test_input(fixture.inbox()?, &fixture.session, &next, "later prompt")?;
    let future = grapt_session::instruction::InstructionUpdate {
        seq: grapt_types::EventSeq::new(65_535),
        changes: vec![grapt_session::instruction::InstructionChange::Removed {
            key: grapt_types::InstructionKey::new("future/source").ok_or("future key")?,
        }],
    };
    let (earlier, _, _) = continuation.request_with_instructions("inspect", false, &[future])?;
    assert_eq!(
        earlier.len(),
        baseline.len(),
        "replaying an earlier input cannot acquire future instruction updates"
    );
    Ok(())
}
