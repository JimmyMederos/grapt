//! Assistant rows built through the real DTOs, for doubles and witnesses.
use super::*;
use grapt_api::wire::{
    SessionMessageAssistantDtoContentItem as ContentItem, SessionMessageAssistantDtoFinish,
    SessionMessageInfoDto, SessionStructuredErrorDto, TokenUsageInfoDto,
};

/// The time every built row carries.
const BUILT_AT: f64 = 1_700_000_000_000.0;

/// Build one real assistant message carrying ordered content.
pub fn assistant_message(
    id: &str,
    items: &[MessageItem],
    finish: Option<DurableFinish>,
    usage: Option<(u64, u64)>,
    error: Option<DurableError>,
) -> Result<SessionMessageInfoDto, WireError> {
    let tokens = usage_tokens(usage)?;
    let message_id = message_id(id)?;
    let content = items
        .iter()
        .map(content_item)
        .collect::<Result<Vec<_>, _>>()?;
    assistant_row(
        message_id,
        content,
        finish_dto(finish),
        tokens,
        error.as_ref(),
    )
}

/// Durable token accounting, when the producer measured any. `None` stays
/// absent rather than becoming a zero block: an interrupted turn has no usage,
/// and a record that said `in 0 out 0` would be reporting a measurement that
/// was never taken.
fn usage_tokens(usage: Option<(u64, u64)>) -> Result<Optional<TokenUsageInfoDto>, WireError> {
    use grapt_api::wire::TokenUsageInfoDtoCache;
    let Some((input, output)) = usage else {
        return Ok(Optional::absent());
    };
    Ok(Optional::present(TokenUsageInfoDto::new(
        Required::new(finite(input as f64)?),
        Required::new(finite(output as f64)?),
        Required::new(finite(0.0)?),
        Required::new(TokenUsageInfoDtoCache::new(
            Required::new(finite(0.0)?),
            Required::new(finite(0.0)?),
        )),
    )))
}

/// One item of an assistant message's ordered content.
fn content_item(item: &MessageItem) -> Result<ContentItem, WireError> {
    use grapt_api::wire::{
        SessionMessageAssistantReasoningDto, SessionMessageAssistantReasoningDtoTime,
        SessionMessageAssistantReasoningDtoType, SessionMessageAssistantTextDto,
        SessionMessageAssistantTextDtoType,
    };
    Ok(match item {
        MessageItem::Tool(tool) => tool_content_item(tool)?,
        MessageItem::Text(text) => {
            ContentItem::Text(Box::new(SessionMessageAssistantTextDto::new(
                Required::new(SessionMessageAssistantTextDtoType::Text),
                Required::new(dto_string(text)?),
                Optional::absent(),
            )))
        }
        MessageItem::Reasoning(text) => {
            ContentItem::Reasoning(Box::new(SessionMessageAssistantReasoningDto::new(
                Required::new(SessionMessageAssistantReasoningDtoType::Reasoning),
                Required::new(dto_string(text)?),
                Optional::absent(),
                Optional::present(SessionMessageAssistantReasoningDtoTime::new(
                    Required::new(finite(BUILT_AT)?),
                    Optional::absent(),
                )),
            )))
        }
    })
}

fn finish_dto(finish: Option<DurableFinish>) -> Optional<SessionMessageAssistantDtoFinish> {
    use SessionMessageAssistantDtoFinish as F;
    match finish {
        None => Optional::absent(),
        Some(DurableFinish::Stop) => Optional::present(F::Stop),
        Some(DurableFinish::Error) => Optional::present(F::Error),
        Some(DurableFinish::ToolCalls) => Optional::present(F::ToolCalls),
        Some(DurableFinish::Unknown | DurableFinish::Other) => Optional::present(F::Unknown),
    }
}

fn structured_error(kind: &str, message: &str) -> Result<SessionStructuredErrorDto, WireError> {
    Ok(SessionStructuredErrorDto::new(
        Required::new(dto_string(kind)?),
        Required::new(dto_string(message)?),
    ))
}

/// One assistant row from the double's agent and model, carrying `content`.
fn assistant_row(
    message_id: MessageWireId,
    content: Vec<ContentItem>,
    finish: Optional<SessionMessageAssistantDtoFinish>,
    tokens: Optional<TokenUsageInfoDto>,
    error: Option<&DurableError>,
) -> Result<SessionMessageInfoDto, WireError> {
    use grapt_api::wire::{
        ModelRefDto, SessionMessageAssistantDto, SessionMessageAssistantDtoTime,
        SessionMessageAssistantDtoType,
    };
    let constant = |what: &'static str, value: &str| WireError::Invalid {
        what,
        value: value.to_owned(),
    };
    let agent = WireId::parse("agent_double".to_owned())
        .ok_or_else(|| constant("agent id", "agent_double"))?;
    let model_id = WireId::parse("m1".to_owned()).ok_or_else(|| constant("model id", "m1"))?;
    let provider_id =
        WireId::parse("p1".to_owned()).ok_or_else(|| constant("provider id", "p1"))?;
    let model = ModelRefDto::new(
        Required::new(model_id),
        Required::new(provider_id),
        Optional::absent(),
    );
    let content = BoundedVec::try_new(content).map_err(|reason| WireError::Invalid {
        what: "assistant content",
        value: reason.to_owned(),
    })?;
    let time =
        SessionMessageAssistantDtoTime::new(Required::new(finite(BUILT_AT)?), Optional::absent());
    let error = match error {
        Some(error) => Optional::present(structured_error(&error.kind, &error.message)?),
        None => Optional::absent(),
    };
    Ok(SessionMessageInfoDto::Assistant(Box::new(
        SessionMessageAssistantDto {
            kind: Required::new(SessionMessageAssistantDtoType::Assistant),
            id: Required::new(message_id),
            metadata: Optional::absent(),
            time: Required::new(time),
            agent: Required::new(agent),
            model: Required::new(model),
            content: Required::new(content),
            snapshot: Optional::absent(),
            finish,
            cost: Optional::absent(),
            tokens,
            // `observedUsage` is the provider's own partial accounting. This
            // encoder reports only what the durable record measured, so the
            // observation stays absent rather than echoing `tokens` back as if
            // the provider had confirmed it.
            observed_usage: Optional::absent(),
            error,
            // No retry: a message this encoder builds was produced once.
            retry: Optional::absent(),
        },
    )))
}

/// Build one assistant message carrying a single tool call.
pub fn assistant_tool_message_in(
    id: &str,
    name: &str,
    call_id: &str,
    state: DurableToolState,
) -> Result<SessionMessageInfoDto, WireError> {
    let tool = DurableTool {
        duration_ms: None,
        id: WireId::parse(call_id.to_owned()).ok_or_else(|| WireError::Invalid {
            what: "tool call id",
            value: call_id.to_owned(),
        })?,
        name: name.to_owned(),
        state,
        progress: Vec::new(),
    };
    assistant_message(id, &[MessageItem::Tool(tool)], None, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_input_is_reported_before_an_oversized_name() {
        let name = "n".repeat(grapt_api::wire::limits::MAX_DTO_STRING_BYTES + 1);
        let state = DurableToolState::Completed {
            input: "not json".to_owned(),
            output: String::new(),
        };
        let refused =
            assistant_tool_message_in("msg_000000000001", &name, "call_000000000001", state);
        assert!(matches!(
            refused,
            Err(WireError::Invalid {
                what: "tool input",
                ..
            })
        ));
    }
}
