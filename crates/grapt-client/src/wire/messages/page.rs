//! Reading one durable message page into the rows the transcript folds.
use super::compaction;
use super::footer;
use super::{decode_tool, row_id, DurableError, DurableFinish, DurableMessage, MessageItem};
use crate::wire::{cache, decode_page, limits, MessageWireId, WireError};
use grapt_api::wire::{
    SessionMessageAssistantDto, SessionMessageInfoDto, SessionMessageShellDto,
    SessionMessageSystemDto, SessionMessagesResponseDto,
};

/// What a decoded re-list page yielded.
#[derive(Debug, Clone, PartialEq)]
pub struct MessagePage {
    pub previous: Option<String>,
    pub messages: Vec<DurableMessage>,
    /// The cursor to ask for the next page with, if the server offered one.
    ///
    /// Presence is an OFFER to page, not a claim that there is more. What
    /// earns liveness is following it to exhaustion.
    pub next: Option<String>,
    /// Rows or content items this client cannot PRESENT, though they decoded.
    ///
    /// Never silently zero: the transcript says what it is not showing. It does
    /// NOT mean the history is incomplete, and it must never be used to claim
    /// that — the rows were read, they are simply not drawn.
    pub unsupported: usize,
    /// How many rows the wire page actually carried, before this client
    /// dropped any it cannot present.
    ///
    /// The EXHAUSTION SIGNAL, and it has to come from the raw page: a page
    /// carrying only unsupported rows decodes to zero messages, and a walk that
    /// read "no messages" as "no more history" stopped early while the server
    /// was still offering a cursor — silently truncating the transcript and
    /// then blaming the rows it had discarded.
    pub rows: usize,
    /// Durable row identities aligned with messages, used by the tail owner.
    pub ids: Vec<MessageWireId>,
}

/// Decode a real `SessionMessagesResponseDto`.
pub fn decode_messages(bytes: &[u8]) -> Result<MessagePage, WireError> {
    let dto: SessionMessagesResponseDto = decode_page(bytes, limits()?)?;
    let next = cursor_next(dto.cursor().get());
    let previous = dto
        .cursor()
        .get()
        .previous()
        .as_value()
        .map(|value| value.as_str().to_owned());
    let mut messages = Vec::new();
    let mut unsupported = 0usize;
    let rows = dto.data().get().as_slice().len();
    let mut ids = Vec::new();
    for row in dto.data().get().as_slice() {
        ids.push(row_id(row));
        match decode_row(row)? {
            Some(message) => messages.push(message),
            // Every other member of the frozen union decodes but has no
            // presentation here yet. It keeps its IDENTITY so the transcript can
            // name what it is holding, and it is counted so the screen can say
            // how much it is not drawing. It is NOT evidence of missing
            // history: the row was read.
            None => {
                unsupported += 1;
                messages.push(DurableMessage::Unsupported {
                    kind: union_tag(row),
                });
            }
        }
    }
    Ok(MessagePage {
        previous,
        next,
        messages,
        rows,
        ids,
        unsupported,
    })
}

/// A cursor offers another page; only following it establishes completeness.
fn cursor_next(cursor: &grapt_api::wire::SessionMessagesResponseDtoCursor) -> Option<String> {
    cursor
        .next()
        .as_value()
        .map(|value| value.as_str().to_owned())
}

/// The transcript row a durable row presents as, or `None` for a member that
/// has no presentation yet.
fn decode_row(row: &SessionMessageInfoDto) -> Result<Option<DurableMessage>, WireError> {
    Ok(Some(match row {
        SessionMessageInfoDto::User(user) => {
            let text = user.text().get().as_str().to_owned();
            if crate::wire::submission::is_seat_startup(user.metadata().as_present())? {
                DurableMessage::SeatStartup { text }
            } else {
                DurableMessage::User { text }
            }
        }
        SessionMessageInfoDto::Synthetic(prompt) => DurableMessage::Automated {
            text: prompt.text().get().as_str().to_owned(),
        },
        SessionMessageInfoDto::Assistant(assistant) => decode_assistant(assistant)?,
        // `system` carries the product's own account of what happened — the
        // failure explanation a user needs most — so it is RENDERED.
        SessionMessageInfoDto::System(system) => decode_system(system)?,
        SessionMessageInfoDto::Compaction(row) => compaction::decode(row.as_ref())?,
        SessionMessageInfoDto::Shell(shell) => decode_shell(shell)?,
        _ => return Ok(None),
    }))
}

fn decode_assistant(assistant: &SessionMessageAssistantDto) -> Result<DurableMessage, WireError> {
    let items = assistant_items(assistant)?;
    let finish = assistant.finish().as_present().map(|value| {
        use grapt_api::wire::SessionMessageAssistantDtoFinish as F;
        match value {
            F::Stop => DurableFinish::Stop,
            F::Error => DurableFinish::Error,
            F::ToolCalls => DurableFinish::ToolCalls,
            F::Unknown => DurableFinish::Unknown,
            _ => DurableFinish::Other,
        }
    });
    let usage = durable_usage(assistant);
    // The durable structured error, read as the two strings it is. `type` is a
    // free-form `DtoString` on the contract, so it is transported verbatim and
    // interpreted in ONE place, in the projection, rather than folded into a
    // vocabulary here.
    let error = assistant.error().as_present().map(|error| DurableError {
        kind: error.kind().get().as_str().to_owned(),
        message: error.message().get().as_str().to_owned(),
    });
    let cache = cache::assistant(assistant)?;
    Ok(DurableMessage::Assistant {
        items,
        finish,
        usage,
        cache: Box::new(cache),
        footer: Some(Box::new(footer::decode(assistant, usage, cache))),
        error,
    })
}

/// The assistant message's ordered content, in order.
fn assistant_items(assistant: &SessionMessageAssistantDto) -> Result<Vec<MessageItem>, WireError> {
    use grapt_api::wire::SessionMessageAssistantDtoContentItem as Item;
    assistant
        .content()
        .get()
        .as_slice()
        .iter()
        .map(|item| {
            Ok(match item {
                Item::Text(text) => MessageItem::Text(text.text().get().as_str().to_owned()),
                Item::Reasoning(reasoning) => {
                    MessageItem::Reasoning(reasoning.text().get().as_str().to_owned())
                }
                Item::Tool(tool) => MessageItem::Tool(decode_tool(tool)?),
            })
        })
        .collect()
}

/// Durable usage. The live `session.usage.updated` frames are not in the
/// re-list, so a rebuilt projection that ignored this reported `usage -` for a
/// turn whose cost the record knew exactly — observed against the real
/// product, which returned 157 input and 10 output tokens for a turn the
/// reopened screen then described as unmeasured.
fn durable_usage(assistant: &SessionMessageAssistantDto) -> Option<(u64, u64)> {
    let tokens = assistant.tokens().as_present()?;
    // `FiniteF64` exposes no accessor, so its value is read back through its
    // own `Serialize` — the same route the wire takes, and the same one
    // `form_fields` uses for an open object. A parallel reader would be a
    // second way to interpret a contract value.
    let count = |value: &grapt_api::wire::FiniteF64| -> Option<u64> {
        let number = serde_json::to_value(value).ok()?.as_f64()?;
        // The frozen field is a finite number, not an integer. A negative or
        // fractional count is a value this client cannot render as tokens, and
        // rounding one into a plausible number would be inventing an
        // observation.
        (number >= 0.0 && number.fract() == 0.0).then_some(number as u64)
    };
    Some((count(tokens.input().get())?, count(tokens.output().get())?))
}

fn decode_system(system: &SessionMessageSystemDto) -> Result<DurableMessage, WireError> {
    let text = system.text().get().as_str().to_owned();
    let metadata =
        serde_json::to_value(system.metadata().as_present()).map_err(|error| WireError::Codec {
            reason: error.to_string(),
        })?;
    let failure = metadata
        .get("executionFailure")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    Ok(if failure {
        DurableMessage::ExecutionFailure { text }
    } else {
        DurableMessage::System { text }
    })
}

/// A command the person ran directly: what they typed, its kept output and
/// how it ended, as one block. Absent output and an absent exit stay absent.
fn decode_shell(shell: &SessionMessageShellDto) -> Result<DurableMessage, WireError> {
    let row = serde_json::to_value(shell).map_err(|error| WireError::Codec {
        reason: error.to_string(),
    })?;
    let command = row["command"].as_str().unwrap_or_default();
    let mut text = format!("$ {command}\n");
    let output = &row["output"];
    if let Some(body) = output["output"].as_str() {
        if output["truncated"] == true {
            text.push_str(&format!(
                "… last {} of {} bytes\n",
                body.len(),
                output["size"]
            ));
        }
        text.push_str(body);
        if !body.is_empty() && !body.ends_with('\n') {
            text.push('\n');
        }
    }
    // The frozen status has no member for a refusal or a lost result; the
    // product names those in `metadata.outcome`.
    let outcome = row["metadata"]["outcome"].as_str();
    text.push_str(
        &match (row["status"].as_str(), row["exit"].as_f64(), outcome) {
            (_, _, Some("refused")) => "refused; it did not run".to_owned(),
            (_, _, Some("lost")) => "result unavailable".to_owned(),
            (Some("exited"), Some(code), _) => format!("exit {code}"),
            (Some("timeout"), _, _) => "timed out; stopped".to_owned(),
            (Some("killed"), _, _) => "stopped".to_owned(),
            (Some("running"), _, _) => "running…".to_owned(),
            (status, _, _) => status.unwrap_or("ended").to_owned(),
        },
    );
    Ok(DurableMessage::Shell { text })
}

/// The frozen union tag for a durable message row.
///
/// Spelled out rather than derived, so an added member is a COMPILE error here
/// and gets a deliberate decision about presentation instead of silently
/// becoming another anonymous placeholder.
fn union_tag(row: &SessionMessageInfoDto) -> &'static str {
    use grapt_api::wire::SessionMessageInfoDto as Row;
    match row {
        Row::AgentSelected(_) => "agent-switched",
        Row::ModelSelected(_) => "model-switched",
        Row::User(_) => "user",
        Row::Synthetic(_) => "synthetic",
        Row::System(_) => "system",
        Row::Skill(_) => "skill",
        Row::Shell(_) => "shell",
        Row::Assistant(_) => "assistant",
        Row::Compaction(_) => "compaction",
    }
}
