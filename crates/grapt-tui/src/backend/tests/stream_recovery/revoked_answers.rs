//! A command whose answer crosses a closed stream: a conversation cut's own
//! invalidation closes it, so only the cut's success is confirmed there; a
//! refusal or a lost answer stays unconfirmed, and so does any other write.
use super::*;
use crate::backend::Outcome;

/// Run `command` while the service closes the stream on `suffix` and then
/// answers `status`; the command's settled notice and whether it consumed.
fn across_closed_stream(
    command: &str,
    suffix: &'static str,
    status: u16,
) -> Result<(String, bool)> {
    let (double, _, second) = seeded()?;
    let mut service = Service::new(double);
    service.close_on = Some((suffix, status));
    let wire = Wire::start(service, &second)?;
    wire.until(|update| update.prompt_ready && update.connection.connected)?;
    let id = wire.command(Command::Submit(command.into()))?;
    let update = wire.until(|update| update.outcomes.iter().any(|settled| settled.id == id))?;
    wire.serving(|service| service.log.contains(&"closed"))?;
    let done = update
        .outcomes
        .into_iter()
        .find_map(|settled| match settled.outcome {
            Outcome::Command(done) if settled.id == id => Some(done),
            _ => None,
        })
        .ok_or("the command settled without its completion")?;
    Ok((done.notice, done.consume))
}

#[test]
fn a_rewind_whose_own_cut_closes_its_stream_is_confirmed() -> Result {
    let (notice, _) = across_closed_stream("/rewind", "/rewind", 200)?;
    assert!(notice.contains("Conversation rewound"), "{notice}");
    Ok(())
}

#[test]
fn a_refused_or_lost_rewind_across_a_closed_stream_stays_unconfirmed() -> Result {
    for status in [409, 404, 500, 0] {
        let (notice, _) = across_closed_stream("/rewind", "/rewind", status)?;
        assert!(
            notice.contains("Rewind outcome unknown"),
            "{status}: {notice}"
        );
    }
    Ok(())
}

#[test]
fn another_write_answered_across_a_closed_stream_is_not_trusted() -> Result {
    let (notice, consumed) = across_closed_stream("/rename Fresh title", "/rename", 200)?;
    assert!(
        !consumed && !notice.contains("Session renamed"),
        "a rename across a closed stream was trusted: {notice}"
    );
    Ok(())
}
