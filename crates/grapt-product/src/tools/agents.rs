// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: parent-scoped durable operation view, bounded pagination.

use super::*;
use grapt_types::SubagentOperationId;

pub(super) use grapt_extensions::tool_names::LIST_AGENTS_TOOL;
pub(super) const LIST_AGENTS_DESCRIPTION: &str = "List self/parent IDs and direct children, including settled states; no transcripts. Pages ≤ 64; pass next_cursor as cursor.";

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct ListAgentsArguments {
    pub(super) cursor: Option<NonEmptyString>,
}

impl ToolArguments for ListAgentsArguments {
    const TOOL_NAME: &'static str = LIST_AGENTS_TOOL;

    fn provider_schema() -> String {
        // Responses strict mode requires every published property, so the
        // cursor must accept null; null means the first page, never an
        // invented token.
        serde_json::json!({"type":"object","additionalProperties":false,
            "properties":{
                "cursor":{"type":["string","null"],"minLength":1,"description":"next_cursor from the previous page; null for the first page."}
            },
            "required":[]}).to_string()
    }
}

pub(super) fn prepare_list(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, AgentListError> {
    let args: ListAgentsArguments = decode_tool_input(input)?;
    let after = args
        .cursor
        .map(|cursor| {
            if cursor.as_str().len() > 512 {
                return Err(AgentListError::CursorTooLong);
            }
            SubagentOperationId::new(cursor.into_inner()).ok_or(AgentListError::InvalidCursor)
        })
        .transpose()?;
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        target: EffectTarget::AgentList { after },
        capability: CapabilityId::derive(&resolved),
        action: LIST_AGENTS_TOOL.to_owned(),
        resource: "direct child agent states".to_owned(),
    })
}

pub(super) async fn run_list(
    seam: &crate::application::tool_seam::ChildSeam,
    parent: &SessionId,
    after: Option<&SubagentOperationId>,
    cancellation: &ToolCancellation,
) -> Result<Vec<u8>, AgentListError> {
    let application = seam
        .get()
        .ok_or(AgentListError::Unbound)?
        .upgrade()
        .ok_or(AgentListError::ApplicationGone)?;
    let parent = parent.clone();
    let after = after.cloned();
    let (queued, _live) = tokio::sync::oneshot::channel::<()>();
    let cancellation = cancellation.clone();
    crate::application::read_projection::on_inbox_writer(
        &application.inbox_gateway(),
        move |inbox| {
            if queued.is_closed() || cancellation.cancelled_by().is_some() {
                return Err(AgentListError::Cancelled);
            }
            list_on(inbox.store(), &parent, after.as_ref())
        },
    )
    .await
}

fn list_on(
    store: &grapt_store::EventStore,
    parent: &SessionId,
    after: Option<&SubagentOperationId>,
) -> Result<Vec<u8>, AgentListError> {
    let page = grapt_session::subagent::service::list_children_on(store, parent, after)?;
    let agents: Vec<_> = page
        .children
        .iter()
        .map(|child| {
            let queued =
                grapt_session::subagent::service::queued_followups_on(store, &child.child)?;
            let latest = grapt_session::subagent::service::latest_followup_on(store, &child.child)?;
            Ok(serde_json::json!({
                "agent_id": child.child.as_str(),
                "operation_id": child.operation.as_str(),
                "status": child.status,
                "mode": child.mode.as_str(),
                "queued_followups": queued,
                "latest_followup": latest.as_ref().map(crate::wire_dto::followup_receipt_json),
            }))
        })
        .collect::<Result<Vec<_>, AgentListError>>()?;
    let caller = grapt_session::subagent::service::child_context_on(store, parent)?;
    serde_json::to_vec(&serde_json::json!({
        "agent_id": parent.as_str(),
        "parent_agent_id": caller.as_ref().map(|context| context.parent.as_str()),
        "agents": agents,
        "next_cursor": page.next.as_ref().map(SubagentOperationId::as_str),
    }))
    .map_err(AgentListError::Json)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum AgentListError {
    #[error("agent cursor exceeds 512 bytes")]
    CursorTooLong,
    #[error("invalid agent cursor")]
    InvalidCursor,
    #[error("the child execution seam was never bound")]
    Unbound,
    #[error("the application is gone; child states are unavailable")]
    ApplicationGone,
    #[error("agent list cancelled before reading")]
    Cancelled,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Writer(#[from] crate::application::read_projection::InboxDispatchError),
    #[error("{0}")]
    Service(#[from] grapt_session::subagent::SubagentError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_and_unknown_arguments_are_rejected() -> Result<(), String> {
        for raw in [r#"{"cursor":""}"#, r#"{"parent":"ses_foreign"}"#] {
            let input = BoundedToolInput::new(raw.as_bytes().to_vec())
                .map_err(|error| error.to_string())?;
            assert!(prepare_list(Path::new("/tmp"), &input).is_err());
        }
        let raw = serde_json::json!({"cursor": "x".repeat(513)}).to_string();
        let input = BoundedToolInput::new(raw.into_bytes()).map_err(|error| error.to_string())?;
        assert!(prepare_list(Path::new("/tmp"), &input).is_err());
        Ok(())
    }

    #[test]
    fn strict_mode_null_fill_lists_from_the_first_page() -> Result<(), String> {
        let mut schema: serde_json::Value =
            serde_json::from_str(&ListAgentsArguments::provider_schema())
                .map_err(|error| error.to_string())?;
        for keyword in ["anyOf", "oneOf", "allOf"] {
            assert!(schema.get(keyword).is_none());
        }
        schema["required"] = serde_json::json!(["cursor"]);
        let value = serde_json::json!({"cursor":null});
        schema::validate(
            &schema.to_string(),
            &serde_json::to_vec(&value).map_err(|error| error.to_string())?,
        )?;
        let input = BoundedToolInput::new(value.to_string().into_bytes())
            .map_err(|error| error.to_string())?;
        prepare_list(Path::new("/tmp"), &input).map_err(|error| error.to_string())?;
        Ok(())
    }
}
