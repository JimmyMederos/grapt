//! Preserve the inherited inputs and mark where the child's own task begins.
use super::*;

pub(super) struct ForkLineage {
    /// The first local execution start of a fork; `u64::MAX` before one.
    pub(super) inherited_before: Option<u64>,
    pub(super) parent: Option<grapt_types::SessionId>,
    pub(super) child_input: Option<u64>,
}

impl DurableContinuation {
    pub(super) fn fork_lineage<S: grapt_session::inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
    ) -> Result<ForkLineage, ContextError> {
        // Forks rebuild their instruction prefix and copied conversation positions.
        // Anthropic signatures bind to the original prefix, so inherited thinking
        // cannot continue it. Execution starts are never copied by the fork owner:
        // the first local start distinguishes inherited from the child's own state.
        let inherited_before = if grapt_session::SessionStore::over(inbox.store())
            .history_fork_origin(&self.session)
            .map_err(|error| error.to_string())?
            != self.session
        {
            let first: Option<i64> = inbox.store().connection().query_row(
                "SELECT (SELECT seq FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
                 AND type = 'session.execution.started.1' ORDER BY seq LIMIT 1)",
                [self.session.as_str()],
                |row| row.get(0),
            ).map_err(|error| error.to_string())?;
            Some(
                first
                    .map(u64::try_from)
                    .transpose()
                    .map_err(|_| "local execution has a negative sequence")?
                    .unwrap_or(u64::MAX),
            )
        } else {
            None
        };
        let child = if inherited_before.is_some() {
            grapt_session::subagent::SubagentService::child_context_on(inbox.store(), &self.session)
                .map_err(|error| error.to_string())?
        } else {
            None
        };
        let child_input = match (child.as_ref(), inherited_before) {
            (Some(_), Some(start)) => {
                let initial = inbox
                    .original_promoted_input_before(
                        &self.session,
                        grapt_types::EventSeq::new(start),
                    )
                    .map_err(|error| error.to_string())?
                    .ok_or("forked child execution has no initial promoted input")?;
                Some(
                    inbox
                        .promoted_cursor(&self.session, &initial)
                        .map_err(|error| error.to_string())?
                        .ok_or("forked child's initial input has no promotion position")?,
                )
            }
            _ => None,
        };
        Ok(ForkLineage {
            inherited_before,
            parent: child.map(|child| child.parent),
            child_input,
        })
    }

    /// The subagent role boundary at the child's first local execution, when
    /// that position is inside the read window and below the ceiling.
    pub(super) fn push_subagent_boundary(
        &self,
        conversation: &mut Conversation,
        lineage: &ForkLineage,
        ceiling: u64,
        from: Option<grapt_types::EventSeq>,
        until: Option<grapt_types::EventSeq>,
    ) -> Result<(), ContextError> {
        let Some(boundary) = lineage.inherited_before.filter(|seq| {
            *seq < ceiling
                && from.is_none_or(|from| *seq >= from.value())
                && until.is_none_or(|until| *seq < until.value())
        }) else {
            return Ok(());
        };
        let Some(parent) = lineage.parent.as_ref() else {
            return Ok(());
        };
        // Place the role boundary beside the child's first task, after
        // inherited history. Its immutable execution position keeps the
        // child's own signed replay prefix stable on later requests.
        let role = if lock(&self.redeemer).as_ref().is_some_and(|target| {
            target.family().is_anthropic()
                && !grapt_provider::supports_anthropic_system_updates(target.model())
        }) {
            MessageRole::User
        } else {
            MessageRole::System
        };
        conversation.push(
            boundary,
            CodexInputItem::Message(InputMessage {
                role,
                content: format!(
                    "Session ID: {}\n\nYou are a newly spawned subagent of Session {parent}. The conversation before your first task is inherited parent history. The preceding parent turn and its spawn request are already fulfilled: the spawn was carried out by creating this child. Do not re-execute the parent turn or repeat its spawn, waits, or other instructions. Follow your separate child task and later messages addressed to you. Complete your work and report to your parent.",
                    self.session,
                ),
            }),
        )
    }
}
