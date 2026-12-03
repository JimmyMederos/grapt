//! Assistant rows built through the real DTOs, for doubles and witnesses.
use super::*;
use grapt_api::u3a::{
    SessionMessageAssistantDtoContentItem as ContentItem, SessionMessageAssistantDtoFinish,
    SessionMessageAssistantToolDtoState, SessionMessageInfoDto, SessionStructuredErrorDto,
    TokenUsageInfoDto,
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
    use grapt_api::u3a::TokenUsageInfoDtoCache;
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

fn message_id(id: &str) -> Result<MessageWireId, WireError> {
    WireId::parse(id.to_owned()).ok_or_else(|| WireError::Invalid {
        what: "message id",
        value: id.to_owned(),
    })
}

/// One item of an assistant message's ordered content.
fn content_item(item: &MessageItem) -> Result<ContentItem, WireError> {
    use grapt_api::u3a::{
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
    use grapt_api::u3a::{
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
        SessionMessageAssistantDto::new(
            Required::new(SessionMessageAssistantDtoType::Assistant),
            Required::new(message_id),
            Optional::absent(),
            Required::new(time),
            Required::new(agent),
            Required::new(model),
            Required::new(content),
            Optional::absent(),
            finish,
            Optional::absent(),
            tokens,
            // `observedUsage` is the provider's own partial accounting. This
            // encoder reports only what the durable record measured, so the
            // observation stays absent rather than echoing `tokens` back as if
            // the provider had confirmed it.
            Optional::absent(),
            error,
            // No retry: a message this encoder builds was produced once.
            Optional::absent(),
        ),
    )))
}

/// What a built tool row should say it was doing.
///
/// The double needs every arm the contract has, or the client's rendering of an
/// errored or completed call would have no witness at all.
#[derive(Debug, Clone)]
pub enum ToolStateDouble {
    Running,
    Completed {
        input: String,
        output: String,
    },
    Error {
        input: String,
        kind: String,
        message: String,
    },
}

pub fn assistant_tool_message(id: &str, name: &str) -> Result<SessionMessageInfoDto, WireError> {
    assistant_tool_message_in(id, name, "call_000000000001", ToolStateDouble::Running)
}

pub fn assistant_tool_message_in(
    id: &str,
    name: &str,
    call_id: &str,
    state: ToolStateDouble,
) -> Result<SessionMessageInfoDto, WireError> {
    use grapt_api::u3a::{
        SessionMessageAssistantToolDto, SessionMessageAssistantToolDtoTime,
        SessionMessageAssistantToolDtoType,
    };
    let message_id = message_id(id)?;
    let call = WireId::parse(call_id.to_owned()).ok_or_else(|| WireError::Invalid {
        what: "tool call id",
        value: call_id.to_owned(),
    })?;
    let state = double_state(&state)?;
    let tool = SessionMessageAssistantToolDto::new(
        Required::new(SessionMessageAssistantToolDtoType::Tool),
        Required::new(call),
        Required::new(dto_string(name)?),
        Optional::absent(),
        Optional::absent(),
        Optional::absent(),
        Required::new(state),
        Required::new(SessionMessageAssistantToolDtoTime::new(
            Required::new(finite(BUILT_AT)?),
            Optional::absent(),
            Optional::absent(),
        )),
    );
    assistant_row(
        message_id,
        vec![ContentItem::Tool(Box::new(tool))],
        Optional::absent(),
        Optional::absent(),
        None,
    )
}

fn double_state(state: &ToolStateDouble) -> Result<SessionMessageAssistantToolDtoState, WireError> {
    use grapt_api::u3a::{
        SessionMessageToolStateCompletedDto, SessionMessageToolStateCompletedDtoStatus,
        SessionMessageToolStateErrorDto, SessionMessageToolStateErrorDtoStatus,
        SessionMessageToolStateRunningDto, SessionMessageToolStateRunningDtoStatus, ToolContentDto,
        ToolTextContentDto, ToolTextContentDtoType,
    };
    Ok(match state {
        ToolStateDouble::Running => SessionMessageAssistantToolDtoState::Running(Box::new(
            SessionMessageToolStateRunningDto::new(
                Required::new(SessionMessageToolStateRunningDtoStatus::Running),
                Required::new(tool_input("{}")?),
                Required::new(empty_object()?),
            ),
        )),
        ToolStateDouble::Completed { input, output } => {
            let content = BoundedVec::try_new(vec![ToolContentDto::TextContent(Box::new(
                ToolTextContentDto::new(
                    Required::new(ToolTextContentDtoType::Text),
                    Required::new(dto_string(output)?),
                ),
            ))])
            .map_err(|reason| WireError::Invalid {
                what: "tool content",
                value: reason.to_owned(),
            })?;
            SessionMessageAssistantToolDtoState::Completed(Box::new(
                SessionMessageToolStateCompletedDto::new(
                    Required::new(SessionMessageToolStateCompletedDtoStatus::Completed),
                    Required::new(tool_input(input)?),
                    Required::new(content),
                    Optional::absent(),
                ),
            ))
        }
        ToolStateDouble::Error {
            input,
            kind,
            message,
        } => SessionMessageAssistantToolDtoState::Error(Box::new(
            SessionMessageToolStateErrorDto::new(
                Required::new(SessionMessageToolStateErrorDtoStatus::Error),
                Required::new(tool_input(input)?),
                Required::new(structured_error(kind, message)?),
                Optional::absent(),
                Optional::absent(),
            ),
        )),
    })
}

/// A tool input object, decoded from its JSON text as the wire would carry it.
fn tool_input(text: &str) -> Result<grapt_api::u3a::ToolInputObject, WireError> {
    let invalid = || WireError::Invalid {
        what: "tool input",
        value: text.to_owned(),
    };
    let value: serde_json::Value = serde_json::from_str(text).map_err(|_| invalid())?;
    serde_json::from_value(value).map_err(|_| invalid())
}

/// `OpenObject` has no public constructor, so an empty one is DECODED through
/// its own `Deserialize` — the same route the wire takes. A parallel
/// constructor would be a second way to build a contract value.
fn empty_object() -> Result<grapt_api::u3a::OpenObject, WireError> {
    serde_json::from_slice(b"{}").map_err(|error| WireError::Invalid {
        what: "open object",
        value: error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_input_is_reported_before_an_oversized_name() {
        let name = "n".repeat(grapt_api::u3a::limits::MAX_DTO_STRING_BYTES + 1);
        let state = ToolStateDouble::Completed {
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
