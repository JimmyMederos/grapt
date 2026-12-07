//! Durable effect and execution associations for continuations.
use super::*;

/// Whether `call`'s effect provably never ran: its permission was asked and
/// no reply granted it. There is no durable record that an effect began, so
/// this negative is the strongest fact the log holds, and it is sound because:
/// (a) every tool kind is prepared, then asks through `begin_tool`, and its
///     effect runs only inside `consume_and_run` after authorization;
/// (b) a grant's `permission.replied.2` commits with the reply the effect's
///     lease depends on;
/// (c) only a rejection cascades to other asks, never a grant;
/// (d) one call has at most one ask (`permission_calls_for` refuses more).
/// A call allowed by a configured, saved or session rule writes no ask, so it
/// is never reported as withheld: the log cannot tell whether it ran.
pub(super) fn effect_withheld(
    store: &EventStore,
    session: &SessionId,
    call: &ToolCallId,
) -> Result<bool, String> {
    let reused = super::history_tool::ReusedCalls::read(store, session)?;
    let recorded = reused.recorded(call);
    let asks = scoped_rows(
        store,
        session,
        "permission.asked.2",
        None,
        None,
        Scope::Call(Some(&recorded), "$.source.callID"),
        MAX_CONTINUATION_ROWS,
    )?;
    let mut request = None;
    for (seq, data) in asks {
        let value = serde_json::from_str(&data)
            .map_err(|error| format!("permission ask is not JSON: {error}"))?;
        let Some(PermissionEvent::Asked {
            id, coordinates, ..
        }) = PermissionEvent::decode("permission.asked", 2, &value)
            .map_err(|error| format!("permission ask is corrupt: {error}"))?
        else {
            continue;
        };
        let source = coordinates.and_then(|coordinates| coordinates.source);
        let asked_for = match &source {
            Some(source) => tool_source(source)?.map(|(_, asked)| reused.label(&asked, seq)),
            None => None,
        };
        if asked_for.as_ref() != Some(call) {
            continue;
        }
        if request.replace(id).is_some() {
            return Err(format!("tool {call} has duplicate permission asks"));
        }
    }
    let Some(request) = request else {
        return Ok(false);
    };
    let replies = scoped_rows(
        store,
        session,
        "permission.replied.2",
        None,
        None,
        Scope::Request(&request),
        MAX_CONTINUATION_ROWS,
    )?;
    for (_, data) in replies {
        let value = serde_json::from_str(&data)
            .map_err(|error| format!("permission reply is not JSON: {error}"))?;
        let Some(PermissionEvent::Replied {
            request: replied,
            reply,
            ..
        }) = PermissionEvent::decode("permission.replied", 2, &value)
            .map_err(|error| format!("permission reply is corrupt: {error}"))?
        else {
            continue;
        };
        if replied == request && reply != grapt_types::PermissionReply::Reject {
            return Ok(false);
        }
    }
    Ok(true)
}

// Query only an exact prior execution boundary and its original promoted identity.
pub(super) fn execution_input_before<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    opening: u64,
) -> Result<Option<MessageId>, String> {
    let start = grapt_store::session_event_queries::bounds::execution_start_before(
        inbox.store(),
        session,
        grapt_types::EventSeq::new(opening),
    )?;
    let Some(start) = start else {
        return Ok(None);
    };
    inbox
        .original_promoted_input_before(session, start)
        .map_err(|error| format!("tool execution input is unreadable: {error}"))
}
