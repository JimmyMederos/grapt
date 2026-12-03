//! A forked child's lineage in its request: the inherited history boundary,
//! the labelled parent message and the subagent role boundary.
use super::*;

/// Where a forked Session's inherited history ends and which parent message
/// its projection labels.
pub(super) struct ForkLineage {
    /// The first local execution start of a fork; `u64::MAX` before one.
    pub(super) inherited_before: Option<u64>,
    /// Whether the fork is a subagent child.
    child: bool,
    /// The parent's last request before the child's initial input.
    pub(super) parent_input: Option<MessageId>,
}

impl DurableContinuation {
    pub(super) fn fork_lineage<S: grapt_inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        users: &[grapt_inbox::PromotedMessage],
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
            grapt_subagent::SubagentService::child_context_on(inbox.store(), &self.session)
                .map_err(|error| error.to_string())?
        } else {
            None
        };
        // Label the parent's last request in this projection: otherwise native
        // Messages merges that unfinished spawn request with the child's task
        // into one User message, inviting the child to perform it again.
        let parent_input = if child.is_some() {
            self.parent_input(inbox, users, inherited_before)?
        } else {
            None
        };
        Ok(ForkLineage {
            inherited_before,
            child: child.is_some(),
            parent_input,
        })
    }

    /// The last parent user message before the child's initial input.
    fn parent_input<S: grapt_inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        users: &[grapt_inbox::PromotedMessage],
        inherited_before: Option<u64>,
    ) -> Result<Option<MessageId>, ContextError> {
        // RuntimeApplication::join records the execution start when the
        // first promotion opens its chain, before joining later Steers.
        // Resolve that original input through the Inbox's existing owner;
        // later inputs, restarts and instruction compaction cannot move it.
        let start = inherited_before.ok_or("child has no local execution boundary")?;
        let initial = inbox
            .original_promoted_input_before(&self.session, grapt_types::EventSeq::new(start))
            .map_err(|error| error.to_string())?
            .ok_or("forked child execution has no initial promoted input")?;
        let boundary = inbox
            .promoted_cursor(&self.session, &initial)
            .map_err(|error| error.to_string())?
            .ok_or("forked child's initial input has no promotion position")?;
        Ok(users
            .iter()
            .rev()
            .find(|user| user.seq < boundary && user.kind == grapt_inbox::PromotedInputKind::User)
            .map(|user| user.input.clone()))
    }

    /// Every user input, the parent's labelled as historical.
    pub(super) fn push_users(
        &self,
        conversation: &mut Conversation,
        users: &[grapt_inbox::PromotedMessage],
        parent_input: Option<&MessageId>,
    ) -> Result<(), ContextError> {
        for user in users {
            let mut item = user_input::input(&self.artifacts, user)?;
            if parent_input == Some(&user.input) {
                let labelled = |text: &str| {
                    format!(
                    "Historical user message to the parent session, before this child was created:\n<parent_message>\n{text}\n</parent_message>"
                )
                };
                match &mut item {
                    CodexInputItem::Message(message) => {
                        message.content = labelled(&message.content)
                    }
                    CodexInputItem::ImageUser { text, .. } => {
                        *text = CodexToolText::try_new(labelled(text.as_str()))
                            .map_err(|error| error.to_string())?;
                    }
                    _ => return Err("parent input is not a user message".into()),
                }
            }
            conversation.push(user.seq, item)?;
        }
        Ok(())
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
        if !lineage.child {
            return Ok(());
        }
        // Place the role boundary beside the child's first task, after
        // inherited history. Its immutable execution position keeps the
        // child's own signed replay prefix stable on later requests.
        let role = if lock(&self.redeemer).as_ref().is_some_and(|target| {
            target.family() == grapt_provider::ProtocolFamily::AnthropicMessages
                && !grapt_provider::supports_anthropic_system_updates(target.model())
        }) {
            // The legacy protocol accepts the harness advisory as a
            // contextual User fragment, as in the upstream boundary.
            MessageRole::User
        } else {
            MessageRole::System
        };
        conversation.push(
            boundary,
            CodexInputItem::Message(InputMessage {
                role,
                content: "You are a newly spawned subagent. Your inherited parent history ends at the labelled historical parent message. User messages after that message are addressed to this child: follow your own task and later addressed input. The parent's pending spawn has already been carried out by creating this child. Do not repeat inherited spawns or waits. Complete your work and report to your parent.".to_owned(),
            }),
        )
    }
}
