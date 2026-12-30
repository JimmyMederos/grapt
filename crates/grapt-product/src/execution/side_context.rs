//! Read a settled conversation through its ordinary context reconstruction owner.
use super::inbox_access::InboxAccessError;
use super::*;
use grapt_store::session_event_queries::SessionQueryError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SideContextError {
    #[error("Wait for this response before asking a side question.")]
    Active,
    #[error("The Session changed while preparing the side question; try again.")]
    Changed,
    #[error("{0}")]
    Read(#[from] InboxAccessError<SideContextReadError>),
    #[error("{0}")]
    Head(#[from] InboxAccessError<SessionQueryError>),
    #[error("{0}")]
    Context(#[from] crate::continuation::context_error::ContextError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SideContextReadError {
    #[error("Complete a response in this Session before using /side.")]
    Empty,
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    Head(#[from] SessionQueryError),
    #[error("{0}")]
    Instructions(#[source] crate::instructions::InstructionSnapshotError),
}

impl LiveExecutor {
    pub(super) fn side_context(
        &self,
        session: &SessionId,
        target: &ResolvedModelTarget,
        targets: &Arc<dyn crate::target_authority::ProductTargetAuthority>,
    ) -> Result<Vec<grapt_provider::CodexInputItem>, SideContextError> {
        if self.active_executions().iter().any(|(id, _)| id == session) {
            return Err(SideContextError::Active);
        }
        use crate::instructions::PrefixShape;
        let shape = match targets.protocol_family() {
            // Nothing else would tell this unsaved request its Session.
            grapt_provider::ProtocolFamily::VertexAnthropic => PrefixShape::Whole,
            family => PrefixShape::for_family(family),
        };
        let owner = session.clone();
        let (head, input, mut instructions) = self.location.access.read_blocking(move |inbox| {
            let session = &owner;
            let input = inbox
                .promoted_messages(session, grapt_session::MAX_TOOL_CALL_PAGE_ROWS)?
                .into_iter()
                .last()
                .ok_or(SideContextReadError::Empty)?;
            let instructions = crate::instructions::snapshot(inbox, session, shape)
                .map_err(SideContextReadError::Instructions)?;
            if instructions.is_empty() {
                return Err(SideContextReadError::Empty);
            }
            Ok((head(inbox, session)?, input, instructions))
        })?;
        let continuation = DurableContinuation::new(
            self.location.access.gateway(),
            self.location.tools.artifacts_for(session),
            session.clone(),
            input.input,
        );
        continuation.select_target_with_effort(
            target,
            targets.protocol_family(),
            targets.effort_policy(),
            targets.replay_endpoint(),
        );
        let (history, _, _) = continuation.request_with_instructions(&input.text, false, &[])?;
        let owner = session.clone();
        if head
            != self
                .location
                .access
                .read_blocking(move |inbox| self::head(inbox, &owner))?
        {
            return Err(SideContextError::Changed);
        }
        instructions.push(grapt_provider::CodexInputItem::Message(grapt_provider::InputMessage {
            role: grapt_provider::MessageRole::System,
            content: "Answer the following side question from this conversation snapshot. This question and answer are not saved in the conversation. Answer in text; no tools are available.".into(),
        }));
        instructions.extend(history);
        Ok(instructions)
    }
}

fn head<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
) -> Result<Option<u64>, SessionQueryError> {
    grapt_store::session_event_queries::bounds::head(inbox.store(), session)
        .map(|head| head.map(grapt_types::EventSeq::value))
}
