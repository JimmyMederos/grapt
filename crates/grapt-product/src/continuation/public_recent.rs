//! The product side of the public recent value: the engine projection
//! bound to this history owner's decoded tool rows, and the projected units
//! lifted into the wire text the compaction publishes.

use grapt_api::wire::Utf16Text;
use grapt_engine::continuation::recent::{
    RecentPreparationError, RecentProjectionError, WindowError, WindowToolRows,
};
use grapt_engine::continuation::rows::{BoundedWindow, StoredCall, StoredOutput};
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::write::EventStore;
use grapt_types::{SessionId, ToolCallId};

use super::history_tool::{stored_calls_for, stored_outputs_for};

/// The recent projection's tool rows, decoded by the tool-history owner
/// with its reused-call, permission and image identities.
#[derive(Debug)]
pub(crate) struct DurableToolRows;

impl grapt_engine::continuation::retained_facts::ToolCallLookup for DurableToolRows {
    fn call_in_window(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        window: BoundedWindow,
        call: &ToolCallId,
    ) -> Result<Option<StoredCall>, WindowError> {
        Ok(
            stored_calls_for(store, session, artifacts, window, Some(call), None)?
                .into_iter()
                .next(),
        )
    }
}

impl WindowToolRows for DurableToolRows {
    fn calls(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        window: BoundedWindow,
        budget: &mut usize,
    ) -> Result<Vec<StoredCall>, WindowError> {
        stored_calls_for(store, session, artifacts, window, None, Some(budget))
    }

    fn outputs(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        window: BoundedWindow,
        budget: (&mut usize, &[StoredCall]),
    ) -> Result<Vec<StoredOutput>, WindowError> {
        stored_outputs_for(store, session, artifacts, window, None, Some(budget))
    }
}

/// Projected units as the wire text. The projection clips to the DTO
/// string bound by the same measure, so a refusal here is a broken bound,
/// reported rather than truncated.
pub(crate) fn wire_text(units: Vec<u16>) -> Result<Utf16Text, RecentProjectionError> {
    Utf16Text::try_new(units).map_err(RecentProjectionError::InvalidPublishedText)
}

/// Product-owned seams injected into `grapt-engine::continuation` request
/// assembly and compaction summarization.
pub(super) struct ProductContinuationHost;

pub(super) fn unpreviewed_builtin_tools() -> Vec<&'static str> {
    crate::tools::BUILTIN_TOOL_NAMES
        .iter()
        .copied()
        .filter(|tool| !super::shell_preview::is_previewed_tool(tool))
        .collect()
}

pub(super) fn preview_budget<'a>(
    unpreviewed: &'a [&'static str],
) -> grapt_store::session_event_queries::boundary::PreviewBudget<'a> {
    grapt_store::session_event_queries::boundary::PreviewBudget {
        cap: super::shell_preview::MAX_BYTES,
        unpreviewed_tools: unpreviewed,
    }
}

impl grapt_engine::continuation::user_input::UserImageReplay for ProductContinuationHost {
    fn replay_user_image(
        &self,
        receipt: &str,
    ) -> Result<grapt_provider::InputImages, Box<dyn std::error::Error + Send + Sync + 'static>>
    {
        crate::tools::image::replay(receipt)
            .map(|(_, images)| images)
            .map_err(|error| Box::new(error) as _)
    }
}

impl grapt_engine::continuation::request_context::RequestContextHost for ProductContinuationHost {
    fn tool_call_lookup(&self) -> &dyn grapt_engine::continuation::retained_facts::ToolCallLookup {
        &DurableToolRows
    }

    fn require_resolved_effects(
        &self,
        store: &EventStore,
        session: &SessionId,
    ) -> Result<(), grapt_engine::continuation::context_error::ContextError> {
        crate::application::orphaned_effects::require_resolved_effects(store, session)
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn child_parent_session(
        &self,
        store: &EventStore,
        session: &SessionId,
    ) -> Result<Option<SessionId>, grapt_engine::continuation::context_error::ContextError> {
        grapt_session::subagent::service::child_context_on(store, session)
            .map(|child| child.map(|child| child.parent))
            .map_err(|error| {
                grapt_engine::continuation::context_error::ContextError::SubagentContextUnreadable(
                    Box::new(error),
                )
            })
    }

    fn unpreviewed_builtin_tools(&self) -> Vec<&'static str> {
        unpreviewed_builtin_tools()
    }

    fn preview_budget<'a>(
        &self,
        unpreviewed: &'a [&'static str],
    ) -> Option<grapt_store::session_event_queries::boundary::PreviewBudget<'a>> {
        Some(preview_budget(unpreviewed))
    }

    fn durable_tool_rows(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        from: Option<grapt_types::EventSeq>,
        until: Option<grapt_types::EventSeq>,
    ) -> Result<
        grapt_engine::continuation::request_context::DurableToolHistory,
        grapt_engine::continuation::context_error::ContextError,
    > {
        let permissions =
            super::permission_calls(store, session, from, until).map_err(|error| {
                grapt_engine::continuation::context_error::ContextError::ToolHistoryUnreadable(
                    Box::new(error),
                )
            })?;
        let calls = super::history_tool::stored_calls(store, session, artifacts, from, until)
            .map_err(|error| {
                grapt_engine::continuation::context_error::ContextError::ToolHistoryUnreadable(
                    Box::new(error),
                )
            })?;
        let outputs = super::history_tool::stored_outputs_projected(
            store, session, artifacts, from, until, &calls,
        )
        .map_err(|error| {
            grapt_engine::continuation::context_error::ContextError::ToolHistoryUnreadable(
                Box::new(error),
            )
        })?;
        Ok(
            grapt_engine::continuation::request_context::DurableToolHistory {
                permissions,
                calls,
                outputs,
            },
        )
    }

    fn context_call(
        &self,
        call: ToolCallId,
        tool: grapt_provider::ToolName,
        arguments: grapt_provider::CodexToolText,
        permission_tool: Option<&str>,
    ) -> Result<
        grapt_provider::CodexInputItem,
        grapt_engine::continuation::context_error::ContextError,
    > {
        crate::tools::context_call(call, tool, arguments, permission_tool).map_err(|error| {
            grapt_engine::continuation::context_error::ContextError::Failed(error.to_string())
        })
    }

    fn provider_output(
        &self,
        tool: &grapt_provider::ToolName,
        permission: Option<&grapt_engine::continuation::request_context::PermissionCall>,
        call: &StoredCall,
        output: &StoredOutput,
    ) -> Result<
        grapt_provider::CodexInputItem,
        grapt_engine::continuation::context_error::ContextError,
    > {
        use crate::tools;
        use grapt_provider::{CodexInputItem, CodexToolText};
        let receipt = (tool.as_str() == tools::image::TOOL
            && permission.map_or_else(
                || call.image_read.is_some() || tools::image::has_receipt(output.output.as_str()),
                |held| held.tool.as_str() == "read",
            )
            && output.error.is_none())
        .then(|| tools::image::replay(output.output.as_str()));
        Ok(match receipt {
            Some(Ok((description, images))) => CodexInputItem::ImageToolOutput {
                call: output.call.clone(),
                output: description,
                images,
            },
            // A receipt that does not parse is a lost output, as one
            // failing its digest is.
            Some(Err(error)) => {
                crate::diagnostics::report(format!(
                    "native image receipt of {} is corrupt: {error}",
                    output.call
                ));
                CodexInputItem::ToolOutput {
                    call: output.call.clone(),
                    output: CodexToolText::try_new(
                        grapt_engine::continuation::artifact_reads::unreadable_output(
                            "image output",
                        ),
                    )?,
                    is_error: true,
                }
            }
            None => CodexInputItem::ToolOutput {
                call: output.call.clone(),
                output: super::shell_preview::project(tool.as_str(), &output.call, &output.output)
                    .map_err(|error| {
                        grapt_engine::continuation::context_error::ContextError::ShellPreviewFailed(
                            Box::new(error),
                        )
                    })?,
                is_error: output.error.is_some(),
            },
        })
    }

    fn recovery_anchor<S: ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        session: &SessionId,
        before: grapt_types::EventSeq,
    ) -> Result<
        grapt_engine::continuation::recovery_reference::RecoveryAnchor,
        grapt_engine::continuation::recovery_reference::RecoveryReferenceError,
    > {
        use grapt_engine::continuation::recovery_reference::{
            RecoveryAnchor, RecoveryReferenceError,
        };
        let (message, event) =
            crate::history_coordinates::recovery_point(inbox, session, before)
                .map_err(|error| RecoveryReferenceError::UnreadableAnchor(Box::new(error)))?;
        let older_cursor = message
            .as_ref()
            .map(crate::history_coordinates::older_cursor)
            .transpose()
            .map_err(|error| RecoveryReferenceError::CursorEncoding(Box::new(error)))?;
        Ok(RecoveryAnchor {
            message,
            event,
            older_cursor,
        })
    }

    fn epoch_update(
        &self,
        update: &grapt_session::instruction::InstructionUpdate,
    ) -> grapt_provider::CodexInputItem {
        crate::instructions::epoch_update(update)
    }
}

impl grapt_engine::continuation::summarization::SummarizationHost for ProductContinuationHost {
    fn window_tool_rows(&self) -> &dyn WindowToolRows {
        &DurableToolRows
    }

    fn validate_recent_units(&self, units: &[u16]) -> Result<(), RecentPreparationError> {
        wire_text(units.to_vec())?;
        Ok(())
    }
}
