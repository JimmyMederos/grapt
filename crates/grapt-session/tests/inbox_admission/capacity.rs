//! Promotion can drain every input the Inbox lets its Session queue.
use super::*;

#[test]
fn promotion_row_ceiling_is_enforced_before_admission() -> TestResult {
    prove_capacity(false)
}

#[test]
fn promotion_byte_ceiling_is_enforced_before_admission() -> TestResult {
    prove_capacity(true)
}

fn prove_capacity(bytes: bool) -> TestResult {
    let (mut inbox, session) = fresh()?;
    let (count, text) = if bytes {
        // Eight UTF-8 prompts leave 32 bytes after counting eight-byte IDs.
        (8, "é".repeat(2 * 1024 * 1024 - 6))
    } else {
        (128, "queued".to_owned())
    };
    let submit = |inbox: &mut Inbox, index, text: &str| {
        let event = format!("evt_b_{index:02x}").parse()?;
        let input = format!("msg_b_{index:02x}").parse()?;
        Ok::<_, Box<dyn std::error::Error>>(admit(
            inbox,
            &event,
            &session,
            &input,
            text,
            DeliveryMode::Queue,
        )?)
    };
    if bytes {
        assert!(matches!(
            submit(&mut inbox, 0, &"\n".repeat(4 * 1024 * 1024)),
            Err(error) if matches!(error.downcast_ref(), Some(InboxError::PendingBound("encoded admission bytes")))
        ));
        assert!(inbox
            .input_acceptance(&session, &"msg_b_00".parse()?)?
            .is_none());
    }
    for index in 0..count {
        submit(&mut inbox, index, &text)?;
    }
    assert!(matches!(
        submit(&mut inbox, count - 1, &text)?,
        AdmitOutcome::Reconciled { .. }
    ));
    assert!(matches!(
        submit(&mut inbox, count, "1234567890123456789012345"),
        Err(error) if matches!(error.downcast_ref(), Some(InboxError::PendingBound(_)))
    ));
    let extra = format!("msg_b_{count:02x}").parse()?;
    assert!(inbox.input_acceptance(&session, &extra)?.is_none());
    if bytes {
        let first = "msg_b_00".parse()?;
        assert_eq!(
            inbox
                .input_acceptance(&session, &first)?
                .ok_or("first admission missing")?
                .text,
            text
        );
        submit(&mut inbox, count, "123456789012345678901234")?;
    }
    // Every read shares admission's bounds: the public listing returns each
    // admitted input, the largest included, rather than refusing the queue.
    let listed = inbox.pending_inputs(&session)?;
    assert_eq!(listed.len(), count + usize::from(bytes));
    assert!(listed
        .iter()
        .take(count)
        .all(|pending| pending.text == text));
    let mut mint = minter("pending_capacity");
    for index in 0..count + usize::from(bytes) {
        let promoted = inbox
            .promote_next(&session, PromoteScope::InputAtIdle, &mut mint, 1)?
            .ok_or("queue was not drained")?;
        assert_eq!(promoted.input.as_str(), format!("msg_b_{index:02x}"));
    }
    assert!(inbox.pending_inputs(&session)?.is_empty());
    Ok(())
}
