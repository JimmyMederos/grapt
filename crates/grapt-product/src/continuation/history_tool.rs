use super::*;
mod page;
mod source;
pub(crate) use super::history_error::{BatchFault, ToolHistoryError};
pub(super) use grapt_engine::continuation::reused::{model_terminals, ReusedCalls};
pub(super) use grapt_engine::continuation::tool_history::{
    assemble_calls, decode_permission_calls, decode_tool_identities, ensure_paired,
    merge_identities, permission_calls_for, stored_calls_for, tool_identities,
};
pub(super) use grapt_engine::continuation::tool_outputs::{
    self, failure_line, RawStoredOutput, UNREADABLE,
};
#[cfg(test)]
pub(crate) use source::{history, history_artifact};
pub(crate) use source::{history_snapshot, resolve_session_artifact_excerpt};

#[cfg(test)]
pub(crate) fn tool_projection(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    target: &ToolCallId,
) -> Result<ToolProjection, ToolHistoryError> {
    project_tool(store, artifacts, session, target)
}

pub(crate) fn project_tool(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    target: &ToolCallId,
) -> Result<ToolProjection, ToolHistoryError> {
    let window = BoundedWindow {
        from: None,
        until: None,
        max_rows: MAX_CONTINUATION_ROWS,
    };
    let calls = stored_calls_for(
        store,
        session,
        artifacts,
        &ProductContinuationHost,
        window,
        Some(target),
        None,
    )?;
    let rows = model_terminals(
        store,
        session,
        (window.from, window.until),
        Some(target),
        window.max_rows,
    )?
    .into_iter()
    .map(|row| (row.seq, row.terminal))
    .collect();
    let outputs = tool_outputs::assemble_raw_outputs(
        &ProductContinuationHost,
        rows,
        artifacts,
        None,
        None,
        false,
    )?;

    finish_projection(store, artifacts, session, target, calls, outputs)
}

fn finish_projection(
    store: &EventStore,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    target: &ToolCallId,
    calls: Vec<StoredCall>,
    outputs: Vec<RawStoredOutput>,
) -> Result<ToolProjection, ToolHistoryError> {
    let mut matching_calls = calls.iter().filter(|entry| entry.call == *target);
    let call = matching_calls
        .next()
        .ok_or_else(|| ToolHistoryError::MissingCall(target.clone()))?;
    if matching_calls.next().is_some() {
        return Err(ToolHistoryError::DuplicateCall(target.clone()));
    }
    let mut matching_outputs = outputs.iter().filter(|entry| entry.call == *target);
    let output = matching_outputs.next();
    if matching_outputs.next().is_some() {
        return Err(ToolHistoryError::DuplicateTerminal(target.clone()));
    }
    // A receipt that does not parse is a lost output, as one failing its
    // digest is, so every history view shows the same failed outcome.
    let corrupt_image = output.and_then(|output| corrupt_image_receipt(call, output));
    if let Some(error) = &corrupt_image {
        crate::diagnostics::report(format!(
            "native image receipt of {target} is corrupt: {error}"
        ));
    }
    // Empty arguments mean {} (as the provider sink reads them); any other
    // malformed stored call is reported, never a reason to fail the history
    // read, and with it the turn.
    let arguments = call.arguments.as_str();
    let (input, input_invalid) = if arguments.trim().is_empty() {
        (serde_json::json!({}), None)
    } else {
        match serde_json::from_str::<serde_json::Value>(arguments) {
            Ok(input) if input.is_object() => (input, None),
            Ok(_) => (
                serde_json::json!({}),
                Some("arguments are not a JSON object".to_owned()),
            ),
            Err(error) => (
                serde_json::json!({}),
                Some(format!("arguments are not JSON: {error}")),
            ),
        }
    };
    Ok(ToolProjection {
        execution: call.execution,
        name: call
            .tool
            .as_ref()
            .map_or("unavailable tool", ToolName::as_str)
            .to_owned(),
        permission_tool: call.permission_tool.clone(),
        image_read: call.image_read,
        input,
        input_invalid,
        output: match corrupt_image {
            Some(_) => super::artifact_reads::unreadable_output("image output"),
            None => output.map_or_else(String::new, |output| output.output.as_str().to_owned()),
        },
        error: match corrupt_image {
            Some(_) => Some(UNREADABLE.to_owned()),
            None => output.and_then(|output| output.error.clone()),
        },
        failure_reason: output.and_then(|output| output.failure_reason),
        settled: output.is_some(),
        never_ran: output.is_none() && effect_withheld(store, session, target)?,
        progress: progress::snapshot(store, session, target, false)?,
        files: if output.is_some_and(|output| !output.capture_failed) {
            files::collect(store, artifacts, session, target, |message| {
                crate::diagnostics::report(message);
            })?
        } else {
            Vec::new()
        },
    })
}

/// Why a settled local image read's receipt does not parse, when it does not.
fn corrupt_image_receipt(
    call: &StoredCall,
    output: &RawStoredOutput,
) -> Option<crate::tools::image::ImageReplayError> {
    use crate::tools::image;
    let receipt = output.output.as_str();
    let image_read = call.tool.as_ref().is_some_and(|tool| {
        grapt_engine::continuation::tool_policies::is_native_image_receipt(
            tool.as_str(),
            call.execution,
            call.permission_tool.as_ref().map(|t| t.as_str()),
            call.image_read.is_some(),
            image::has_receipt(receipt),
        )
    });
    (image_read && output.error.is_none())
        .then(|| image::replay(receipt).err())
        .flatten()
}

#[cfg(test)]
pub(super) fn stored_calls(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    from: Option<grapt_types::EventSeq>,
    until: Option<grapt_types::EventSeq>,
) -> Result<Vec<StoredCall>, ToolHistoryError> {
    grapt_engine::continuation::tool_history::stored_calls(
        store,
        session,
        artifacts,
        &ProductContinuationHost,
        from,
        until,
    )
    .map_err(ToolHistoryError::from)
}

#[cfg(test)]
pub(super) fn stored_outputs(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    from: Option<grapt_types::EventSeq>,
    until: Option<grapt_types::EventSeq>,
) -> Result<Vec<StoredOutput>, ToolHistoryError> {
    grapt_engine::continuation::tool_history::stored_outputs_for(
        store,
        session,
        artifacts,
        &ProductContinuationHost,
        BoundedWindow {
            from,
            until,
            max_rows: MAX_CONTINUATION_ROWS,
        },
        None,
        None,
    )
    .map_err(ToolHistoryError::from)
}

#[cfg(test)]
pub(super) fn stored_outputs_projected(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    from: Option<grapt_types::EventSeq>,
    until: Option<grapt_types::EventSeq>,
    calls: &[StoredCall],
) -> Result<Vec<StoredOutput>, ToolHistoryError> {
    grapt_engine::continuation::tool_history::stored_outputs_projected(
        store,
        session,
        artifacts,
        &ProductContinuationHost,
        from,
        until,
        calls,
    )
    .map_err(ToolHistoryError::from)
}

#[cfg(test)]
pub(super) fn stored_calls_for_test(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    window: BoundedWindow,
    target: Option<&ToolCallId>,
    budget: Option<&mut usize>,
) -> Result<Vec<StoredCall>, recent::WindowError> {
    grapt_engine::continuation::tool_history::stored_calls_for(
        store,
        session,
        artifacts,
        &ProductContinuationHost,
        window,
        target,
        budget,
    )
}

#[cfg(test)]
pub(super) fn stored_outputs_for_test(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    window: BoundedWindow,
    target: Option<&ToolCallId>,
    budget: Option<(&mut usize, &[StoredCall])>,
) -> Result<Vec<StoredOutput>, recent::WindowError> {
    grapt_engine::continuation::tool_history::stored_outputs_for(
        store,
        session,
        artifacts,
        &ProductContinuationHost,
        window,
        target,
        budget,
    )
}
