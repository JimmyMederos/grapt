//! Project one durable history segment, sharing the request's reasoning allowance.

use std::collections::BTreeSet;

use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_types::EventSeq;

use super::{assistant, exchanges, lineage, Conversation, RequestContextConfig, UserWindow};
use crate::continuation::context_error::{Bound, ContextError};
use crate::continuation::retained::RetainedContext;
use crate::continuation::rows::{
    context_item_sizes, ContextBytes, MAX_CONTEXT_BYTES, MAX_CONTEXT_IMAGE_BYTES,
    MAX_REQUEST_IMAGES,
};
use crate::continuation::tool_outputs::ToolOutputFormatHost;
use crate::continuation::{
    mail, output_recovery, shell_preview, structural, user_input, user_shell,
};
use crate::response_order::ResponseOrder;

pub(super) struct Segment<'a> {
    kind: Kind<'a>,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
    history: exchanges::DurableHistory,
}

pub(super) enum Kind<'a> {
    Tail {
        retained: Option<&'a RetainedContext>,
        continuation_required: bool,
    },
    Preserved(&'a RetainedContext),
}

pub(super) struct Projected {
    pub(super) rows: Vec<(u64, CodexInputItem)>,
    pub(super) bytes: ContextBytes,
    pub(super) messages: Vec<grapt_session::AssistantMessage>,
    pub(super) response_order: ResponseOrder,
    pub(super) mail: BTreeSet<u64>,
    pub(super) unknown_effects: BTreeSet<u64>,
    pub(super) unknown_notices: BTreeSet<u64>,
    pub(super) reasoning_omitted: Option<super::ReasoningOmission>,
}

impl<'a> Segment<'a> {
    // Load the tail before checking lineage or reading any preserved history.
    // Projection itself runs prefix first, so it gets first claim on reasoning.
    pub(super) fn load<S: ExposedStore>(
        config: &RequestContextConfig<'_>,
        host: &dyn ToolOutputFormatHost,
        inbox: &Inbox<S>,
        from: Option<EventSeq>,
        until: Option<EventSeq>,
        kind: Kind<'a>,
    ) -> Result<Self, ContextError> {
        refuse_declared_overflow(config, host, inbox, from, until)?;
        let history = exchanges::durable_history(config, host, inbox, from, until)?;
        Ok(Self {
            kind,
            from,
            until,
            history,
        })
    }

    pub(super) fn project<S: ExposedStore>(
        self,
        config: &RequestContextConfig<'_>,
        host: &dyn ToolOutputFormatHost,
        inbox: &Inbox<S>,
        window: &UserWindow,
        lineage: &lineage::ForkLineage,
        reasoning_bytes: &mut usize,
    ) -> Result<Projected, ContextError> {
        let Self {
            kind,
            from,
            until,
            history,
        } = self;
        let (retained, continuation_required, preserved_prefix_until) = match kind {
            Kind::Tail {
                retained,
                continuation_required,
            } => (retained, continuation_required, None),
            Kind::Preserved(retained) => (Some(retained), false, until),
        };
        let mut conversation = Conversation::default();
        for user in &window.users {
            conversation.push(user.seq, user_input::input(config.artifacts, user, host)?)?;
        }
        lineage::push_subagent_boundary(
            config,
            &mut conversation,
            lineage,
            window.ceiling,
            from,
            until,
        )?;
        let scope = assistant::AssistantScope {
            ceiling: window.ceiling,
            inherited_before: lineage.inherited_before,
            summarized: retained.map(|context| context.source_head.value()),
            rewritten_at: retained.map(|context| context.rewritten_at),
            preserved_prefix_until,
        };
        let projection = assistant::push_assistant_content(
            config,
            &mut conversation,
            &history,
            host.builtin_tools(),
            &scope,
            reasoning_bytes,
        )?;
        let current_exchanges = exchanges::push_tool_exchanges(
            config,
            host,
            inbox,
            &mut conversation,
            &history,
            window,
            &projection.native_search_calls,
        )?;
        if continuation_required && current_exchanges == 0 && retained.is_none() {
            return Err("continued Step has no complete durable tool exchange".into());
        }
        push_delivered_rows(
            config,
            inbox,
            &mut conversation,
            &history.messages,
            (from, until),
            window.ceiling,
        )?;

        let mut unknown_notices = BTreeSet::new();
        if preserved_prefix_until.is_some() {
            // Merge preserved unknown-effect notices BEFORE ResponseOrder::prepare and
            // target/join validation so nested unknown effects never split tool groups
            // and `is_valid_for_target` checks the exact emitted sequence.
            let shown: BTreeSet<u64> = conversation.rows.iter().map(|(seq, _)| *seq).collect();
            for (seq, notice) in crate::continuation::unknown_effects::notices_in_prefix(
                inbox.store(),
                config.session,
                window.ceiling,
                &shown,
            )? {
                conversation.push(seq, notice)?;
                unknown_notices.insert(seq);
            }
        }
        order_segment(
            kind,
            conversation,
            history,
            unknown_notices,
            projection.reasoning_omitted,
        )
    }
}

/// Validate durable positions and charge only reasoning with a surviving response.
fn order_segment(
    kind: Kind<'_>,
    conversation: Conversation,
    history: exchanges::DurableHistory,
    unknown_notices: BTreeSet<u64>,
    reasoning_omitted: Option<super::ReasoningOmission>,
) -> Result<Projected, ContextError> {
    let Conversation {
        mut rows,
        mut bytes,
        mail,
        recorded,
        unknown_effects,
    } = conversation;
    rows.sort_by_key(|(seq, _)| *seq);
    if rows.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(match kind {
            Kind::Tail { .. } => "two conversation items claim the same durable sequence",
            Kind::Preserved(_) => "two preserved prefix items claim the same durable sequence",
        }
        .into());
    }
    let mut response_order = ResponseOrder::prepare(
        &rows,
        &history.messages,
        &history.calls.as_slice(),
        &recorded,
    )
    .map_err(|error| error.to_string())?;
    let stranded = response_order.take_stranded_reasoning(&rows);
    rows.retain(|(seq, item)| {
        let kept = !stranded.contains(seq);
        if !kept {
            bytes = bytes.saturating_sub(context_item_sizes(item));
        }
        kept
    });
    let mut messages = history.messages;
    messages.retain(|message| response_order.contains_message(message));

    Ok(Projected {
        rows,
        bytes,
        messages,
        response_order,
        mail,
        unknown_effects,
        unknown_notices,
        reasoning_omitted,
    })
}

fn refuse_declared_overflow<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
) -> Result<(), ContextError> {
    let unpreviewed = shell_preview::unpreviewed_builtin_tools(host.builtin_tools());
    let over = structural::declared_bytes_over(
        inbox,
        config.artifacts,
        config.session,
        from,
        until,
        Some(shell_preview::preview_budget(&unpreviewed)),
    )?;
    match over {
        Some(over) => match over.kind {
            grapt_store::session_event_queries::boundary::DeclaredBytesKind::Text => Err(
                ContextError::over_bytes(Bound::Conversation, MAX_CONTEXT_BYTES + 1),
            ),
            grapt_store::session_event_queries::boundary::DeclaredBytesKind::Images => Err(
                ContextError::over_image_bytes(Bound::Conversation, MAX_CONTEXT_IMAGE_BYTES + 1),
            ),
            grapt_store::session_event_queries::boundary::DeclaredBytesKind::ImageCount => Err(
                ContextError::over_images(Bound::Conversation, MAX_REQUEST_IMAGES + 1),
            ),
        },
        None => Ok(()),
    }
}

/// Mail, presented operation mail, output recovery notices and direct
/// shell commands below the ceiling.
fn push_delivered_rows<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    inbox: &Inbox<S>,
    conversation: &mut Conversation,
    messages: &[grapt_session::AssistantMessage],
    (from, until): (Option<EventSeq>, Option<EventSeq>),
    ceiling: u64,
) -> Result<(), ContextError> {
    for (seq, item) in mail::rows(inbox.store(), config.session, from, until, ceiling)? {
        conversation.push(seq, item)?;
    }
    for (seq, content) in grapt_session::inbox::operation_mail::presented_rows_classified(
        inbox.store(),
        config.session,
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
        conversation.mail.insert(seq);
    }
    for (seq, item) in output_recovery::rows(inbox, config.session, messages, from, ceiling)? {
        conversation.push(seq, item)?;
    }
    let connection = inbox.store().connection();
    for (seq, item) in user_shell::rows(connection, config.session, from, until, ceiling)
        .map_err(|error| ContextError::from(error.to_string()))?
    {
        conversation.push(seq, item)?;
    }
    Ok(())
}
