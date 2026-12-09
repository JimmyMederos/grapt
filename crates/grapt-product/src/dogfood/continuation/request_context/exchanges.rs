//! Tool call and result exchanges of the durable history.
use super::*;
use crate::dogfood::tools;
use grapt_session::AssistantMessage;

/// The durable tool facts indexed by identity. Each lookup keeps its first
/// match, as the linear scans it replaces.
struct ExchangeIndex<'a> {
    permissions: HashMap<&'a ToolCallId, &'a PermissionCall>,
    messages: HashMap<&'a MessageId, &'a AssistantMessage>,
    outputs: HashMap<&'a ToolCallId, Vec<&'a StoredOutput>>,
}

impl<'a> ExchangeIndex<'a> {
    fn new(history: &'a DurableHistory) -> Self {
        let mut permissions = HashMap::new();
        for entry in &history.permissions {
            permissions.entry(&entry.call).or_insert(entry);
        }
        let mut messages = HashMap::new();
        for message in &history.messages {
            messages.entry(&message.message).or_insert(message);
        }
        let mut outputs: HashMap<_, Vec<_>> = HashMap::new();
        for entry in &history.outputs {
            outputs.entry(&entry.call).or_default().push(entry);
        }
        Self {
            permissions,
            messages,
            outputs,
        }
    }

    /// The call's one terminal below the ceiling; a second is refused.
    fn single_output(
        &self,
        call: &StoredCall,
        ceiling: u64,
    ) -> Result<Option<&'a StoredOutput>, ContextError> {
        let mut matching_outputs = self
            .outputs
            .get(&call.call)
            .into_iter()
            .flatten()
            .copied()
            .filter(|entry| entry.seq < ceiling);
        let Some(output) = matching_outputs.next() else {
            return Ok(None);
        };
        if matching_outputs.next().is_some() {
            return Err(
                format!("tool {} has duplicate durable terminal outputs", call.call).into(),
            );
        }
        Ok(Some(output))
    }
}

/// Calls of one assistant message share its originating input: one indexed
/// read per message, not per call (SC-COMPACT-01 fix 1).
#[derive(Default)]
struct InputAssociations {
    inputs_by_opening: HashMap<u64, MessageId>,
    execution_inputs_by_opening: HashMap<u64, Option<MessageId>>,
}

impl InputAssociations {
    /// The promoted input before the message opened. Association survives
    /// transcript compaction. Read only the durable input identity; older
    /// prompt text must stay in the summary.
    fn promoted_input<S: grapt_session::inbox::ExposedStore>(
        &mut self,
        inbox: &Inbox<S>,
        session: &SessionId,
        opened_at_seq: u64,
    ) -> Result<MessageId, ContextError> {
        if let Some(input) = self.inputs_by_opening.get(&opened_at_seq) {
            return Ok(input.clone());
        }
        let input = inbox
            .promoted_input_before(session, grapt_types::EventSeq::new(opened_at_seq))
            .map_err(|error| format!("tool input association is unreadable: {error}"))?
            .ok_or("tool call has no preceding promoted input")?;
        self.inputs_by_opening.insert(opened_at_seq, input.clone());
        Ok(input)
    }

    /// A busy Steer advances the latest input while the running execution
    /// and its tool runner retain their original input.
    fn require_permission_input<S: grapt_session::inbox::ExposedStore>(
        &mut self,
        inbox: &Inbox<S>,
        session: &SessionId,
        opened_at_seq: u64,
        input: &MessageId,
        permission: &PermissionCall,
    ) -> Result<(), ContextError> {
        let original = match self.execution_inputs_by_opening.get(&opened_at_seq) {
            Some(original) => original.clone(),
            None => {
                let original = queries::execution_input_before(inbox, session, opened_at_seq)?;
                self.execution_inputs_by_opening
                    .insert(opened_at_seq, original.clone());
                original
            }
        };
        // Historical rows without an execution association retain their
        // promoted-input association.
        if original.as_ref().unwrap_or(input) != &permission.input {
            return Err("tool permission names a different originating input".into());
        }
        Ok(())
    }
}

impl DurableContinuation {
    /// Push every call below the ceiling with its outcome. Returns how many
    /// complete exchanges belong to the current input.
    pub(super) fn push_tool_exchanges<S: grapt_session::inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        conversation: &mut Conversation,
        history: &DurableHistory,
        window: &UserWindow,
        native_search_calls: &HashSet<ToolCallId>,
    ) -> Result<usize, ContextError> {
        // A steer admitted into an execution in flight becomes the current
        // input after the turn's exchange was already issued. The exchange a
        // continued Step must carry can therefore originate from the
        // execution's earlier input; a queue input promoted at idle never
        // reopens a finished turn, so only a steer counts those.
        let current_was_steered = inbox
            .store()
            .connection()
            .query_row(
                "SELECT delivery = 'steer' FROM session_message
                 WHERE id = ?1 AND session_id = ?2 AND type IN ('user', 'synthetic')",
                (self.input.as_str(), self.session.as_str()),
                |row| row.get(0),
            )
            .map_err(|error| format!("current input delivery is unreadable: {error}"))?;
        let mut current_exchanges = 0usize;
        let mut associations = InputAssociations::default();
        let index = ExchangeIndex::new(history);
        for call in &history.calls {
            if call.seq >= window.ceiling {
                continue;
            }
            let permission = index.permissions.get(&call.call).copied();
            let message = *index
                .messages
                .get(&call.message)
                .ok_or("tool call has no retained assistant message")?;
            let input = associations.promoted_input(inbox, &self.session, message.opened_at_seq)?;
            if let Some(permission) = permission {
                associations.require_permission_input(
                    inbox,
                    &self.session,
                    message.opened_at_seq,
                    &input,
                    permission,
                )?;
            }
            let Some(output) = index.single_output(call, window.ceiling)? else {
                self.push_unrecorded_outcome(conversation, history, call, &input, window)?;
                continue;
            };
            if output.seq <= call.seq {
                return Err("tool output precedes its call".into());
            }
            let Some(tool) = call.tool.clone() else {
                // Old failed-before-permission calls did not preserve a name.
                // Keep the failure visible without inventing a callable identity.
                push_unnamed(conversation, call, output)?;
                continue;
            };
            if input == self.input || current_was_steered {
                current_exchanges += 1;
            }
            let recorded = RecordedExchange {
                call,
                tool,
                permission,
                output,
            };
            recorded.push(conversation, native_search_calls)?;
        }
        Ok(current_exchanges)
    }

    /// A call with no terminal. A new user input may inspect an old ended
    /// Step. A failed Step can lose an outcome; an ended one can only have
    /// lost it to an unreadable terminal row, which proves nothing. Either is
    /// historical uncertainty, never a successful result or authority to
    /// resume/replay that tool. Live missing outcomes still refuse.
    fn push_unrecorded_outcome(
        &self,
        conversation: &mut Conversation,
        history: &DurableHistory,
        call: &StoredCall,
        input: &MessageId,
        window: &UserWindow,
    ) -> Result<(), ContextError> {
        let ended_before_input = history.messages.iter().find(|message| {
            message.message == call.message
                && message.terminal_committed.as_ref().is_some_and(|position| {
                    position.seq > call.seq && position.seq < window.current_input
                })
        });
        let Some(ended) = ended_before_input.filter(|_| *input != self.input) else {
            return Err(format!("tool {} has no durable terminal output", call.call).into());
        };
        let from = match ended.terminal {
            Some(grapt_session::StepTerminal::Failed { .. }) => " from a failed Step",
            _ => "",
        };
        conversation.push(
            call.seq,
            CodexInputItem::Message(InputMessage {
                role: MessageRole::Assistant,
                content: format!(
                    "[Historical tool {}{from} has no readable recorded outcome. Its effects are unknown. Inspect current state before deciding on new work; this is not an instruction to replay it.]",
                    call.call
                ),
            }),
        )
    }
}

fn push_unnamed(
    conversation: &mut Conversation,
    call: &StoredCall,
    output: &StoredOutput,
) -> Result<(), ContextError> {
    conversation.push(
        call.seq,
        CodexInputItem::Message(InputMessage {
            role: MessageRole::Assistant,
            content: format!(
                "[Historical tool {} has no recorded name; its recorded outcome follows: {}]",
                call.call,
                output.output.as_str()
            ),
        }),
    )
}

/// A named call with its one terminal.
struct RecordedExchange<'a> {
    call: &'a StoredCall,
    tool: ToolName,
    permission: Option<&'a PermissionCall>,
    output: &'a StoredOutput,
}

impl RecordedExchange<'_> {
    fn push(
        self,
        conversation: &mut Conversation,
        native_search_calls: &HashSet<ToolCallId>,
    ) -> Result<(), ContextError> {
        let Self {
            call,
            tool,
            permission,
            output,
        } = self;
        if call.execution == grapt_types::ToolExecution::ProviderHosted {
            if native_search_calls.contains(&call.call) {
                return Ok(());
            }
            // A hosted result is recorded data, never a function exchange
            // that this harness may execute. Native adapter replay is
            // captured separately as opaque provider-owned content.
            return conversation.push(call.seq,
                CodexInputItem::Message(InputMessage {
                    role: MessageRole::Assistant,
                    content: format!("[Provider-hosted tool {}. Outcome: {}.\nArguments: {}\nRecorded result: {}]",
                        tool.as_str(), if output.error.is_some() { "failed" } else { "completed" },
                        call.arguments.as_str(), output.output.as_str()),
                }));
        }
        let provider_output = provider_output(&tool, permission, call, output)?;
        conversation.push(
            call.seq,
            tools::context_call(
                call.call.clone(),
                tool,
                call.arguments.clone(),
                permission.map(|held| held.tool.as_str()),
            )
            .map_err(|error| ContextError::Failed(error.to_string()))?,
        )?;
        conversation.push(output.seq, provider_output)
    }
}

/// A function call's result item: a native image receipt when the call read
/// an image, otherwise its text output.
fn provider_output(
    tool: &ToolName,
    permission: Option<&PermissionCall>,
    call: &StoredCall,
    output: &StoredOutput,
) -> Result<CodexInputItem, ContextError> {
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
                output: CodexToolText::try_new(artifact_reads::unreadable_output("image output"))
                    .map_err(|error| error.to_string())?,
                is_error: true,
            }
        }
        None => CodexInputItem::ToolOutput {
            call: output.call.clone(),
            output: shell_preview::project(tool.as_str(), &output.call, &output.output)?,
            is_error: output.error.is_some(),
        },
    })
}
