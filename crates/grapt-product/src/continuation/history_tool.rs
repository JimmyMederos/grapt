use super::*;
mod decoded;
mod page;
mod source;
pub(crate) use super::history_error::{BatchFault, ToolHistoryError};
#[cfg(test)]
pub(crate) use source::history;
pub(crate) use source::history_snapshot;
#[cfg(test)]
mod skill_failure_tests;
pub(super) use decoded::{
    merge_identities, permission_calls as decode_permission_calls,
    tool_identities as decode_tool_identities,
};
pub(super) use grapt_engine::continuation::reused::{model_terminals, ReusedCalls};
pub(super) use grapt_engine::continuation::tool_outputs::{
    self, failure_line, RawStoredOutput, ToolOutputFormatHost, UNREADABLE,
};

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
    let calls = stored_calls_for(store, session, artifacts, window, Some(target), None)?;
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
        &ProductToolOutputHost,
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
            files::collect(store, artifacts, session, target)?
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
    let image_read = call.execution == grapt_types::ToolExecution::Local
        && call
            .tool
            .as_ref()
            .is_some_and(|tool| tool.as_str() == image::TOOL)
        && call.permission_tool.as_ref().map_or_else(
            || call.image_read.is_some() || image::has_receipt(receipt),
            |tool| tool.as_str() == "read",
        );
    (image_read && output.error.is_none())
        .then(|| image::replay(receipt).err())
        .flatten()
}

pub(super) fn stored_calls(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    from: Option<grapt_types::EventSeq>,
    until: Option<grapt_types::EventSeq>,
) -> Result<Vec<StoredCall>, ToolHistoryError> {
    stored_calls_for(
        store,
        session,
        artifacts,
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

pub(super) fn stored_calls_for(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    window: BoundedWindow,
    target: Option<&ToolCallId>,
    budget: Option<&mut usize>,
) -> Result<Vec<StoredCall>, recent::WindowError> {
    let reused = ReusedCalls::read(store, session).map_err(ToolHistoryError::from)?;
    let shown = target;
    let recorded = target.map(|target| reused.recorded(target));
    let target = recorded.as_ref();
    let history = SessionHistoryStore::over(store);
    let page = match (target, window.from, window.until) {
        (Some(target), _, _) => history.tool_call_page_for(session, target),
        (None, Some(from), Some(until)) => {
            if window.max_rows == grapt_session::MAX_TOOL_CALL_PAGE_ROWS {
                history.tool_call_page_window_from(session, from, until)
            } else {
                history.tool_call_page_window_from_bounded(
                    session,
                    from,
                    until,
                    window.max_rows,
                    MAX_CONTEXT_BYTES,
                )
            }
        }
        (None, Some(from), None) => history.tool_call_page_from(session, from),
        (None, None, Some(until)) => history.tool_call_page_window(session, until),
        (None, None, None) => history.tool_call_page(session),
    }
    .map_err(|source| recent::WindowError::History {
        prefix: "tool continuation history is unreadable",
        source,
    })?;
    let permissions = permission_calls_for(
        store,
        session,
        (window.from, window.until),
        target,
        window.max_rows,
        &reused,
    )?;
    let identities = tool_identities(
        store,
        session,
        (window.from, window.until),
        target,
        window.max_rows,
        &reused,
    )?;
    let mut calls = assemble_calls(page, permissions, identities, artifacts, budget, &reused)?;
    if let Some(shown) = shown {
        calls.retain(|call| call.call == *shown);
    }
    Ok(calls)
}

fn assemble_calls(
    page: grapt_session::SessionToolCallPage,
    permissions: Vec<PermissionCall>,
    identities: Vec<ToolIdentity>,
    artifacts: &FilesystemArtifactStore,
    mut budget: Option<&mut usize>,
    reused: &ReusedCalls,
) -> Result<Vec<StoredCall>, recent::WindowError> {
    let identities_by_call: HashMap<&ToolCallId, &ToolIdentity> = identities
        .iter()
        .map(|identity| (&identity.call, identity))
        .collect();
    let permissions_by_call: HashMap<&ToolCallId, &PermissionCall> = permissions
        .iter()
        .map(|permission| (&permission.call, permission))
        .collect();
    let mut seen: HashSet<&ToolCallId> = HashSet::new();
    let mut calls: Vec<StoredCall> = Vec::with_capacity(page.rows().len());
    let labels: Vec<ToolCallId> = page
        .rows()
        .iter()
        .map(|row| reused.label(row.call(), row.committed().seq))
        .collect();
    for (row, call) in page.rows().iter().zip(&labels) {
        if !seen.insert(call) {
            return Err(ToolHistoryError::DuplicateCall(call.clone()).into());
        }
        let identity = identities_by_call.get(call).copied();
        if identity
            .is_some_and(|held| held.message != *row.message() || held.seq >= row.committed().seq)
        {
            return Err(ToolHistoryError::IdentityOutOfOrder.into());
        }
        let permission = permissions_by_call.get(call).copied();
        decoded::ensure_paired(identity, permission)?;
        let tool = identity
            .map(|held| held.tool.clone())
            .or_else(|| permission.map(|held| held.tool.clone()));
        if let Some(budget) = budget.as_mut() {
            let charge = recent::TOOL_CALL_LABEL
                .len()
                .checked_add(tool.as_ref().map_or(0, |name| name.as_str().len()))
                .and_then(|value| value.checked_add(1))
                .and_then(|value| value.checked_add(row.payload().length() as usize))
                .and_then(|value| value.checked_add(1))
                .ok_or("recent tool calls overflow the request context bound")?;
            recent::charge_recent(
                budget,
                charge,
                "recent tool calls exceed the request context bound",
            )?;
        }
        let arguments = read_artifact_text(
            artifacts,
            row.payload(),
            row.disposition(),
            "tool arguments",
        )?;
        calls.push(StoredCall {
            seq: row.committed().seq,
            message: row.message().clone(),
            call: call.clone(),
            tool,
            permission_tool: permission.map(|held| held.tool.clone()),
            arguments,
            execution: identity.map_or(grapt_types::ToolExecution::Local, |identity| {
                identity.execution
            }),
            image_read: local_image_read(identity, permission),
        });
    }
    Ok(calls)
}

fn local_image_read(
    identity: Option<&ToolIdentity>,
    permission: Option<&PermissionCall>,
) -> Option<LocalImageRead> {
    let identity = identity?;
    if identity.execution != grapt_types::ToolExecution::Local
        || identity.tool.as_str() != crate::tools::image::TOOL
    {
        return None;
    }
    match permission.map(|held| held.tool.as_str()) {
        Some("read") => Some(LocalImageRead::Permission),
        // Explicit local identities postdate builtin-first routing: a modern
        // local view_image cannot resolve to MCP/plugin code. Legacy v1 calls
        // lack that fact and still need the recorded read permission.
        None if identity.explicit_execution => Some(LocalImageRead::ExplicitLocalIdentity),
        _ => None,
    }
}

#[cfg(test)]
pub(super) fn stored_outputs(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    from: Option<grapt_types::EventSeq>,
    until: Option<grapt_types::EventSeq>,
) -> Result<Vec<StoredOutput>, ToolHistoryError> {
    stored_outputs_for(
        store,
        session,
        artifacts,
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

pub(super) fn stored_outputs_projected(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    from: Option<grapt_types::EventSeq>,
    until: Option<grapt_types::EventSeq>,
    calls: &[StoredCall],
) -> Result<Vec<StoredOutput>, ToolHistoryError> {
    let rows = model_terminals(store, session, (from, until), None, MAX_CONTINUATION_ROWS)?
        .into_iter()
        .map(|row| (row.seq, row.terminal))
        .collect();
    tool_outputs::assemble_outputs(
        &ProductToolOutputHost,
        rows,
        artifacts,
        None,
        Some(calls),
        true,
    )
    .map_err(ToolHistoryError::from)
}

pub(super) fn stored_outputs_for(
    store: &EventStore,
    session: &SessionId,
    artifacts: &FilesystemArtifactStore,
    window: BoundedWindow,
    target: Option<&ToolCallId>,
    budget: Option<(&mut usize, &[StoredCall])>,
) -> Result<Vec<StoredOutput>, recent::WindowError> {
    let rows = model_terminals(
        store,
        session,
        (window.from, window.until),
        target,
        window.max_rows,
    )
    .map_err(ToolHistoryError::from)?;
    let context_calls = if target.is_none() && budget.is_none() {
        Some(stored_calls_for(
            store, session, artifacts, window, None, None,
        )?)
    } else {
        None
    };
    let rows = rows
        .into_iter()
        .map(|row| (row.seq, row.terminal))
        .collect();
    tool_outputs::assemble_outputs(
        &ProductToolOutputHost,
        rows,
        artifacts,
        budget,
        context_calls.as_deref(),
        false,
    )
}

pub(super) struct ProductToolOutputHost;

impl ToolOutputFormatHost for ProductToolOutputHost {
    fn is_previewed_tool(&self, tool: &str) -> bool {
        shell_preview::is_previewed_tool(tool)
    }

    fn project_preview(
        &self,
        tool: &str,
        call: &ToolCallId,
        text: &str,
    ) -> Result<CodexToolText, Box<dyn std::error::Error + Send + Sync + 'static>> {
        shell_preview::project_str(tool, call, text).map_err(|error| Box::new(error) as _)
    }

    fn image_tool_name(&self) -> &str {
        crate::tools::image::TOOL
    }

    fn has_image_receipt(&self, text: &str) -> bool {
        crate::tools::image::has_receipt(text)
    }

    fn replay_image_description(
        &self,
        text: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync + 'static>> {
        crate::tools::image::replay(text)
            .map(|(description, _)| description.as_str().to_owned())
            .map_err(|error| Box::new(error) as _)
    }

    fn codemode_owns(
        &self,
        tool: &str,
        execution: grapt_types::ToolExecution,
        permission_tool: Option<&str>,
    ) -> bool {
        crate::tools::codemode_failure::owns(tool, execution, permission_tool)
    }

    fn codemode_public_cause(
        &self,
        reason: grapt_types::ToolFailureReason,
        prefix: &str,
    ) -> Option<String> {
        crate::tools::codemode_failure::public(reason, prefix)
    }

    fn public_missing_skill_detail(&self, text: &str) -> Option<String> {
        crate::tools::public_missing_skill_detail(text).map(str::to_owned)
    }

    fn native_failure_max_bytes(&self) -> usize {
        crate::tools::native_failure::MAX_BYTES
    }

    fn native_failure_public_detail(
        &self,
        tool: &str,
        action: Option<&str>,
        text: &str,
    ) -> Option<String> {
        crate::tools::native_failure::public_detail(tool, action, true, text).map(str::to_owned)
    }

    fn format_failure_text(&self, text: &str) -> String {
        crate::path_display::failure_text(text).into_owned()
    }

    fn report_diagnostic(&self, message: String) {
        crate::diagnostics::report(message);
    }
}
