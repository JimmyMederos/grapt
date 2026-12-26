//! Durable effect and execution associations for continuations.
use super::history_error::ToolHistoryError;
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
) -> Result<bool, ToolHistoryError> {
    let reused = grapt_engine::continuation::reused::ReusedCalls::read(store, session)?;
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
        let value = serde_json::from_str(&data).map_err(ToolHistoryError::AskJson)?;
        let Some(PermissionEvent::Asked {
            id, coordinates, ..
        }) = PermissionEvent::decode("permission.asked", 2, &value)
            .map_err(ToolHistoryError::AskDecode)?
        else {
            continue;
        };
        let source = coordinates.and_then(|coordinates| coordinates.source);
        let asked_for = match &source {
            Some(source) => grapt_engine::continuation::tool_history::tool_source(source)?
                .map(|(_, asked)| reused.label(&asked, seq)),
            None => None,
        };
        if asked_for.as_ref() != Some(call) {
            continue;
        }
        if request.replace(id).is_some() {
            return Err(ToolHistoryError::DuplicateAsk(call.clone()));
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
        let value = serde_json::from_str(&data).map_err(ToolHistoryError::ReplyJson)?;
        let Some(PermissionEvent::Replied {
            request: replied,
            reply,
            ..
        }) = PermissionEvent::decode("permission.replied", 2, &value)
            .map_err(ToolHistoryError::ReplyDecode)?
        else {
            continue;
        };
        if replied == request && reply != grapt_types::PermissionReply::Reject {
            return Ok(false);
        }
    }
    Ok(true)
}

impl ReadFailure for summarization::SummaryReadError {
    fn read_failed(error: grapt_store::gateway::GatewayError) -> Self {
        Self::GatewayFailed(error)
    }
}

impl DurableContinuation {
    pub(super) fn step_down_preserved_prefix(
        &self,
        mut prepared: summarization::SummaryPreparation,
    ) -> Result<(summarization::SummaryPreparation, bool), summarization::SummaryReadError> {
        self.read_projection(move |reader| {
            let redeemer = lock(&reader.continuation.redeemer).clone();
            let active_lens = lock(&reader.continuation.selected).lens.clone();
            let config = reader
                .continuation
                .context_config(redeemer.as_ref(), active_lens.as_ref());
            let stepped = summarization::step_down_preserved_prefix(
                &config,
                &ProductContinuationHost,
                reader.inbox,
                &mut prepared,
            )?;
            Ok((prepared, stepped))
        })
    }
}
