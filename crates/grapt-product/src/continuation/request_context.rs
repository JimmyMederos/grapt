//! Rebuild the bounded provider request from durable conversation history.
use super::*;

impl DurableContinuation {
    #[cfg(test)]
    pub(super) fn request_context(
        &self,
        prompt: &str,
        continuation_required: bool,
        until: Option<grapt_types::EventSeq>,
        provider_summaries: bool,
    ) -> Result<RequestContext, ContextError> {
        let prompt = prompt.to_owned();
        self.read_projection(move |reader| {
            reader.request_context(&prompt, continuation_required, until, provider_summaries)
        })
    }
}

impl ContinuationRead<'_, '_> {
    pub(super) fn request_context(
        &self,
        prompt: &str,
        continuation_required: bool,
        until: Option<grapt_types::EventSeq>,
        provider_summaries: bool,
    ) -> Result<RequestContext, ContextError> {
        self.continuation.request_context_at(
            self.inbox,
            prompt,
            continuation_required,
            until,
            provider_summaries,
        )
    }
}

mod assistant;
mod exchanges;
mod lineage;

/// The conversation items in their durable positions, with the bytes they
/// charge against the request bound.
#[derive(Default)]
struct Conversation {
    rows: Vec<(u64, CodexInputItem)>,
    bytes: usize,
}

impl Conversation {
    fn push(&mut self, seq: u64, item: CodexInputItem) -> Result<(), ContextError> {
        push_context(&mut self.rows, &mut self.bytes, seq, item)
    }
}

/// The promoted users the request carries, up to and including the current
/// input.
struct UserWindow {
    users: Vec<grapt_session::inbox::PromotedMessage>,
    /// The next user's position: a replay at an earlier input must not
    /// acquire a later user's context.
    ceiling: u64,
    current_input: u64,
}

/// The durable history since the read start that the request projects.
struct DurableHistory {
    permissions: Vec<PermissionCall>,
    calls: Vec<StoredCall>,
    outputs: Vec<StoredOutput>,
    messages: Vec<grapt_session::AssistantMessage>,
}

/// What a retained compaction contributes before the conversation.
struct RetainedParts {
    prefix: Vec<CodexInputItem>,
    summary: Option<String>,
    provider: Vec<CodexInputItem>,
    original_users: bool,
}

impl DurableContinuation {
    fn refuse_declared_overflow<S: grapt_session::inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        from: Option<grapt_types::EventSeq>,
        until: Option<grapt_types::EventSeq>,
    ) -> Result<(), ContextError> {
        let unpreviewed = unpreviewed_builtin_tools();
        let over = structural::declared_bytes_over(
            inbox,
            &self.session,
            from,
            until,
            Some(preview_budget(&unpreviewed)),
        )?;
        match over {
            Some(_) => Err(ContextError::over_bytes(
                Bound::Conversation,
                MAX_CONTEXT_BYTES + 1,
            )),
            None => Ok(()),
        }
    }
}

impl DurableContinuation {
    /// `provider_summaries`: whether a provider compaction may stand for the
    /// history it covered. Grapt's own summarizer, which needs text, and a target
    /// that cannot redeem it rebuild from that durable history instead.
    fn request_context_at<S: grapt_session::inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        prompt: &str,
        continuation_required: bool,
        until: Option<grapt_types::EventSeq>,
        provider_summaries: bool,
    ) -> Result<RequestContext, ContextError> {
        require_resolved_effects(inbox.store(), &self.session)?;
        let retained =
            retained::RetainedContext::load(inbox, &self.artifacts, &self.session, &self.input)?
                .filter(|context| match &context.summary {
                    retained::RetainedSummary::Provider(items) => {
                        provider_summaries && self.redeems(items)
                    }
                    retained::RetainedSummary::Text(_) => true,
                });
        let from = self.read_from(retained.as_ref());
        let window = self.user_window(inbox, retained.as_ref(), from, until, prompt)?;
        self.refuse_declared_overflow(inbox, from, until)?;
        let history = self.durable_history(inbox, from, until)?;
        let mut conversation = Conversation::default();
        let lineage = self.fork_lineage(inbox)?;
        for user in &window.users {
            conversation.push(user.seq, user_input::input(&self.artifacts, user)?)?;
        }
        self.push_subagent_boundary(&mut conversation, &lineage, window.ceiling, from, until)?;
        let scope = assistant::AssistantScope {
            ceiling: window.ceiling,
            inherited_before: lineage.inherited_before,
            // A summary replaces the history it covers, and reasoning from that
            // history no longer continues anything the request carries.
            summarized: retained.as_ref().map(|context| context.source_head.value()),
            rewritten_at: retained.as_ref().map(|context| context.rewritten_at),
        };
        let native_search_calls = self.push_assistant_content(
            &mut conversation,
            &history.messages,
            &history.calls,
            &scope,
        )?;
        let current_exchanges = self.push_tool_exchanges(
            inbox,
            &mut conversation,
            &history,
            &window,
            &native_search_calls,
        )?;
        if continuation_required && current_exchanges == 0 && retained.is_none() {
            return Err("continued Step has no complete durable tool exchange".into());
        }
        self.push_delivered_rows(
            inbox,
            &mut conversation,
            &history.messages,
            (from, until),
            window.ceiling,
        )?;
        self.finish(
            inbox,
            conversation,
            &history,
            (window, lineage.child_input),
            retained,
        )
    }

    /// The promoted users through the current input, which must match the
    /// prompt being continued.
    fn user_window<S: grapt_session::inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        retained: Option<&retained::RetainedContext>,
        from: Option<grapt_types::EventSeq>,
        until: Option<grapt_types::EventSeq>,
        prompt: &str,
    ) -> Result<UserWindow, ContextError> {
        let mut users = self.promoted_users(inbox, retained, from, until)?;
        self.include_current_inputs(inbox, &mut users, retained.map(|context| &context.input))?;
        users.sort_by_key(|user| user.seq);
        let current = users
            .iter()
            .position(|user| user.input == self.input)
            .ok_or_else(|| "current prompt has no promoted durable input".to_owned())?;
        if users[current].text != prompt {
            return Err("current prompt differs from its durable input".into());
        }
        // A replay at an earlier input must not acquire a later user's context.
        let ceiling = users
            .get(current + 1)
            .map(|user| user.seq)
            .unwrap_or(u64::MAX);
        let current_input = users[current].seq;
        users.truncate(current + 1);
        Ok(UserWindow {
            users,
            ceiling,
            current_input,
        })
    }

    /// The promoted users of the read window, from the retained cut when a
    /// descriptor stands.
    fn promoted_users<S: grapt_session::inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        retained: Option<&retained::RetainedContext>,
        from: Option<grapt_types::EventSeq>,
        until: Option<grapt_types::EventSeq>,
    ) -> Result<Vec<grapt_session::inbox::PromotedMessage>, ContextError> {
        match (retained, until) {
            // A summary window starting past the retained cut: the caller
            // chose it within the read bounds, so no descriptor is consulted.
            (_, until) if self.summary_floor().is_some() && from == self.summary_floor() => inbox
                .promoted_messages_floor(
                    &self.session,
                    self.summary_floor()
                        .unwrap_or_else(|| grapt_types::EventSeq::new(0)),
                    until,
                    MAX_CONTINUATION_ROWS,
                ),
            (Some(context), Some(until)) => inbox.promoted_messages_window_from(
                &self.session,
                context.from,
                &context.generation,
                until,
                MAX_CONTINUATION_ROWS,
            ),
            (Some(context), None) => inbox.promoted_messages_from(
                &self.session,
                context.from,
                &context.generation,
                MAX_CONTINUATION_ROWS,
            ),
            (None, Some(until)) => {
                inbox.promoted_messages_window(&self.session, until, MAX_CONTINUATION_ROWS)
            }
            (None, None) => inbox.promoted_messages(&self.session, MAX_CONTINUATION_ROWS),
        }
        .map_err(ContextError::UserHistoryUnreadable)
    }

    /// Permissions, calls and terminals since the read start, then the
    /// folded assistant history.
    fn durable_history<S: grapt_session::inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        from: Option<grapt_types::EventSeq>,
        until: Option<grapt_types::EventSeq>,
    ) -> Result<DurableHistory, ContextError> {
        let permissions = permission_calls(inbox.store(), &self.session, from, until)?;
        let calls = stored_calls(inbox.store(), &self.session, &self.artifacts, from, until)?;
        let outputs = stored_outputs_projected(
            inbox.store(),
            &self.session,
            &self.artifacts,
            from,
            until,
            &calls,
        )?;
        let reader = SessionHistoryStore::over(inbox.store());
        let history = match (from, until) {
            (Some(from), Some(until)) => reader.fold_window_from(&self.session, from, until),
            (Some(from), None) => reader.fold_from(&self.session, from),
            (None, Some(until)) => reader.fold_window(&self.session, until),
            (None, None) => reader.fold(&self.session),
        }
        .map_err(ContextError::AssistantHistoryUnreadable)?;
        let messages = history.messages()?;
        Ok(DurableHistory {
            permissions,
            calls,
            outputs,
            messages,
        })
    }

    /// Mail, presented operation mail, output recovery notices and direct
    /// shell commands below the ceiling.
    fn push_delivered_rows<S: grapt_session::inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        conversation: &mut Conversation,
        messages: &[grapt_session::AssistantMessage],
        (from, until): (Option<grapt_types::EventSeq>, Option<grapt_types::EventSeq>),
        ceiling: u64,
    ) -> Result<(), ContextError> {
        for (seq, item) in mail::rows(inbox.store(), &self.session, from, until, ceiling)? {
            conversation.push(seq, item)?;
        }
        for (seq, content) in grapt_session::inbox::operation_mail::presented_rows_classified(
            inbox.store(),
            &self.session,
            from,
            until,
            ceiling,
            None,
        )? {
            conversation.push(
                seq,
                CodexInputItem::Message(InputMessage {
                    role: MessageRole::User,
                    content,
                }),
            )?;
        }
        for (seq, item) in output_recovery::rows(inbox, &self.session, messages, from, ceiling)? {
            conversation.push(seq, item)?;
        }
        let connection = inbox.store().connection();
        for (seq, item) in user_shell::rows(connection, &self.session, from, until, ceiling)
            .map_err(|error| ContextError::from(error.to_string()))?
        {
            conversation.push(seq, item)?;
        }
        Ok(())
    }

    /// Order the conversation, apply the request bounds and attach what the
    /// retained compaction contributes.
    fn finish<S: grapt_session::inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        conversation: Conversation,
        history: &DurableHistory,
        (window, child_input): (UserWindow, Option<u64>),
        retained: Option<retained::RetainedContext>,
    ) -> Result<RequestContext, ContextError> {
        let Conversation {
            mut rows,
            mut bytes,
        } = conversation;
        rows.sort_by_key(|(seq, _)| *seq);
        if rows.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err("two conversation items claim the same durable sequence".into());
        }
        let efforts = effort::updates(
            &window.users,
            &history.messages,
            window.ceiling,
            lock(&self.redeemer).as_ref(),
        );
        bytes = bytes.saturating_add(
            efforts
                .values()
                .map(|value| value.as_str().len())
                .sum::<usize>(),
        );
        if bytes > MAX_CONTEXT_BYTES {
            return Err(ContextError::over_bytes(Bound::Conversation, bytes));
        }
        let response_order = response_order::ResponseOrder::prepare(
            &rows,
            &history.messages,
            &history.calls.as_slice(),
        )
        .map_err(|error| error.to_string())?;
        let grouped = rows
            .len()
            .saturating_add(response_order.boundaries())
            .saturating_add(usize::from(child_input.is_some()));
        if grouped > MAX_CONTEXT_ITEMS {
            return Err(ContextError::over_items(Bound::ResponseGroups, grouped));
        }
        if grouped.saturating_add(efforts.len()) > MAX_CONTEXT_ITEMS {
            return Err(ContextError::over_items(
                Bound::Conversation,
                grouped.saturating_add(efforts.len()),
            ));
        }
        let identity = retained.as_ref().map(|retained| retained.identity.clone());
        let parts = self.retained_parts(
            inbox,
            retained,
            bytes,
            grouped.saturating_add(efforts.len()),
        )?;
        Ok(RequestContext {
            current_input: window.current_input,
            child_input: child_input
                .filter(|input| window.users.iter().any(|user| user.seq == *input)),
            ceiling: window.ceiling,
            rows,
            response_order,
            efforts,
            summary: parts.summary,
            original_users: parts.original_users,
            provider: parts.provider,
            identity,
            prefix: parts.prefix,
        })
    }

    /// The retained prefix, recovery reference and summary, checked to fit
    /// beside a conversation of `bytes` and `items`.
    fn retained_parts<S: grapt_session::inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        retained: Option<retained::RetainedContext>,
        bytes: usize,
        items: usize,
    ) -> Result<RetainedParts, ContextError> {
        let mut prefix = match &retained {
            Some(retained) => retained_users::prefix(
                inbox,
                &self.artifacts,
                &self.session,
                &retained.input,
                retained.from,
                retained.original_users,
            )?,
            None => Vec::new(),
        };
        if let Some(retained) = &retained {
            prefix.push(recovery_reference::item(
                inbox,
                &self.session,
                &retained.compaction,
                retained.from,
                retained.source_head,
            )?);
        }
        let original_users = retained
            .as_ref()
            .is_some_and(|retained| retained.original_users);
        let (summary, provider) = match retained.map(|retained| retained.summary) {
            Some(retained::RetainedSummary::Text(text)) => (Some(text), Vec::new()),
            Some(retained::RetainedSummary::Provider(items)) => (
                None,
                items
                    .into_iter()
                    .map(CodexInputItem::ProviderReplay)
                    .collect(),
            ),
            None => (None, Vec::new()),
        };
        if summary.is_some() || !provider.is_empty() {
            context_error::retained_fit(
                bytes,
                items,
                &prefix,
                summary.as_deref(),
                &provider,
                original_users,
            )?;
        }
        Ok(RetainedParts {
            prefix,
            summary,
            provider,
            original_users,
        })
    }

    /// Keep the compaction's original input and the current input exact in
    /// their durable positions, even when the retained cut precedes them.
    fn include_current_inputs<S: grapt_session::inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        users: &mut Vec<grapt_session::inbox::PromotedMessage>,
        retained_input: Option<&MessageId>,
    ) -> Result<(), ContextError> {
        for input in retained_input
            .into_iter()
            .chain(std::iter::once(&self.input))
        {
            if !users.iter().any(|user| &user.input == input) {
                let current = inbox.promoted_input(&self.session, input)?;
                users.push(grapt_session::inbox::PromotedMessage {
                    input: input.clone(),
                    kind: grapt_session::inbox::PromotedInputKind::User,
                    text: current.text,
                    description: None,
                    metadata: None,
                    seq: current.seq,
                });
            }
        }
        Ok(())
    }
}

impl RequestContext {
    #[cfg(test)]
    pub(super) fn into_input(self) -> Vec<CodexInputItem> {
        self.into_positioned_input()
            .into_iter()
            .map(|(_, item)| item)
            .collect()
    }

    pub(super) fn into_positioned_input(self) -> Vec<(Option<u64>, CodexInputItem)> {
        let mut input: Vec<_> = self.prefix.into_iter().map(|item| (None, item)).collect();
        if let Some(summary) = self.summary {
            input.push((
                None,
                CodexInputItem::Message(InputMessage {
                    role: MessageRole::Assistant,
                    content: retained_users::labelled_summary(&summary, self.original_users),
                }),
            ));
        }
        input.extend(self.provider.into_iter().map(|item| (None, item)));
        let mut items = self
            .response_order
            .emit_positioned(self.rows, &self.efforts)
            .into_iter()
            .peekable();
        let mut started = false;
        while let Some((seq, item)) = items.next() {
            // A forked child's turn starts before its prompt's effort update:
            // the update belongs to that turn, never to the inherited prefix.
            if !started && self.child_input == Some(seq) {
                let opens = match &item {
                    CodexInputItem::EffortUpdate(_) => items
                        .peek()
                        .is_some_and(|(next, next_item)| *next == seq && user_input(next_item)),
                    other => user_input(other),
                };
                if opens {
                    input.push((None, CodexInputItem::UserTurnStart));
                    started = true;
                }
            }
            input.push((Some(seq), item));
        }
        input
    }
}

fn user_input(item: &CodexInputItem) -> bool {
    matches!(item, CodexInputItem::Message(message) if message.role == MessageRole::User)
        || matches!(item, CodexInputItem::ImageUser { .. })
}

impl DurableContinuation {
    pub(crate) fn request_with_instructions(
        &self,
        prompt: &str,
        continuation_required: bool,
        updates: &[grapt_session::instruction::InstructionUpdate],
    ) -> Result<
        (
            Vec<CodexInputItem>,
            Option<grapt_types::RequestContextIdentity>,
            usize,
        ),
        ContextError,
    > {
        let (prompt, updates) = (prompt.to_owned(), updates.to_vec());
        self.read_projection(move |reader| {
            reader.request_with_instructions(&prompt, continuation_required, &updates)
        })
    }
}

impl ContinuationRead<'_, '_> {
    pub(crate) fn request_with_instructions(
        &self,
        prompt: &str,
        continuation_required: bool,
        updates: &[grapt_session::instruction::InstructionUpdate],
    ) -> Result<
        (
            Vec<CodexInputItem>,
            Option<grapt_types::RequestContextIdentity>,
            usize,
        ),
        ContextError,
    > {
        let mut context = self.request_context(prompt, continuation_required, None, true)?;
        let mut bytes = context
            .rows
            .iter()
            .map(|(_, item)| context_item_bytes(item))
            .sum::<usize>()
            .saturating_add(
                context
                    .efforts
                    .values()
                    .map(|value| value.as_str().len())
                    .sum::<usize>(),
            )
            .saturating_add(context.prefix.iter().map(context_item_bytes).sum::<usize>())
            .saturating_add(context.summary.as_deref().map_or(0, |summary| {
                retained_users::labelled_summary(summary, context.original_users).len()
            }))
            .saturating_add(
                context
                    .provider
                    .iter()
                    .map(context_item_bytes)
                    .sum::<usize>(),
            );
        for update in updates
            .iter()
            .filter(|update| update.seq.value() < context.ceiling)
        {
            push_context(
                &mut context.rows,
                &mut bytes,
                update.seq.value(),
                crate::instructions::epoch_update(update),
            )?;
        }
        // Unknown effects no output shows (nested, or before the retained cut)
        // still warn the model; see `unknown_effects`.
        let shown = context.rows.iter().map(|(seq, _)| *seq).collect();
        let notices = unknown_effects::notices(
            self.inbox.store(),
            &self.continuation.session,
            context.ceiling,
            &shown,
        )?;
        for (seq, notice) in notices {
            push_context(&mut context.rows, &mut bytes, seq, notice)?;
        }
        let background = self.continuation.background.as_ref().map(|notice| {
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: notice.clone(),
            })
        });
        if let Some(item) = &background {
            bytes = bytes.saturating_add(context_item_bytes(item));
            if bytes > MAX_CONTEXT_BYTES {
                return Err(ContextError::over_bytes(Bound::Conversation, bytes));
            }
        }
        let items = context.rows.len()
            + context.response_order.boundaries()
            + context.efforts.len()
            + usize::from(context.child_input.is_some())
            + usize::from(background.is_some());
        if exceeds_item_bound(
            items,
            context.prefix.len(),
            context.summary.as_deref(),
            &context.provider,
        ) {
            return Err(ContextError::over_items(
                Bound::Conversation,
                context_error::retained_items(
                    items,
                    context.prefix.len(),
                    context.summary.as_deref(),
                    &context.provider,
                ),
            ));
        }
        context.rows.sort_by_key(|(seq, _)| *seq);
        if context.rows.windows(2).any(|rows| rows[0].0 == rows[1].0) {
            return Err("instruction update repeats a conversation position".into());
        }
        let identity = context.identity.clone();
        let current = context.current_input;
        let positioned = context.into_positioned_input();
        let protected_from = positioned
            .iter()
            .position(|(seq, _)| *seq == Some(current))
            .ok_or("current input has no projected durable position")?;
        let turn_end = protected_from
            + 1
            + usize::from(matches!(
                positioned.get(protected_from),
                Some((_, CodexInputItem::EffortUpdate(_)))
            ));
        let mut input: Vec<_> = positioned.into_iter().map(|(_, item)| item).collect();
        input.splice(turn_end..turn_end, background);
        Ok((input, identity, protected_from))
    }
}
