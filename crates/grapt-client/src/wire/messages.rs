//! The transcript: durable messages, tools, paging and the fold they feed.
//!
//! Split from `wire.rs` by SUBJECT when that file passed this workspace's
//! module ceiling. Every encode and decode still goes through the real codecs
//! under the real limits; nothing here was rewritten on the way out.

use super::*;
mod compaction;
pub use compaction::{Compaction, CompactionPhase};

mod switched;
mod tool_time;
pub use switched::model_switched_message;
mod footer;
pub use footer::AssistantFooter;
mod assistant_build;
pub use assistant_build::{assistant_message, assistant_tool_message_in};
mod page;
pub use page::{decode_messages, MessagePage};

// ---------------------------------------------------------------------------
// Message list - the durable re-list
// ---------------------------------------------------------------------------

/// One renderable item of an assistant message's ordered content.
///
/// The contract's `SessionMessageAssistantDtoContentItem` also carries `Tool`,
/// which this client does not render yet. It is COUNTED rather than skipped
/// silently, so a transcript missing it cannot claim to be complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageItem {
    Text(String),
    Reasoning(String),
    /// A tool call, IN ITS PLACE in the content sequence.
    ///
    /// It is a member of this enum rather than a parallel list because the
    /// contract carries ONE ordered content array. Decoding tools into a
    /// separate vector and rendering them after the text reordered the
    /// transcript: `[text, tool, text]` came out as `[text, text, tool]`, so a
    /// reader saw an answer that referred to work appearing below it.
    Tool(DurableTool),
}

/// How an assistant message finished, as the contract records it durably.
///
/// This is the DURABLE terminal. The live stream carries
/// `session.execution.*` events; the re-list carries this field. A client that
/// read only the live ones would lose terminal state on every reconnect, which
/// is exactly the kind of hole reconciliation exists to close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DurableFinish {
    Stop,
    Error,
    /// `tool-calls` — the step ended by CALLING A TOOL, so the turn continues.
    ///
    /// Kept apart from `Other` because it is not a terminal at all. The
    /// producer emits it for `AssertedContinue` (`dogfood/mod.rs:635`), and
    /// folding it in with the rest made a mid-turn record settle the execution
    /// as SUCCEEDED — observed on a real screen with an edit permission
    /// pending, `tool edit running` visible, and the footer reading `durable
    /// succeeded`.
    ToolCalls,
    /// `unknown` — the producer has stated NO terminal for this message.
    ///
    /// Absence of information, not success. The producer emits it whenever a
    /// message has no step terminal yet (`dogfood/mod.rs`, the `None` arm), so
    /// EVERY in-flight assistant message carries it — and folding it in with
    /// the rest settled a turn that had not finished.
    Unknown,
    /// Every other closed member of the contract's finish enum.
    Other,
}

/// One durable structured error, carried verbatim.
///
/// `type` is a FREE-FORM `DtoString` on the contract, not a closed enum, so it
/// is kept as the string it is rather than folded into a vocabulary this client
/// would have to invent. Interpretation happens at one place in the projection;
/// this type only transports what the record said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableError {
    pub kind: String,
    pub message: String,
}

/// One durable tool call, as the re-list carries it.
///
/// History owns final state; live progress cannot settle or reopen a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableTool {
    /// Reported run-to-completion time; absent means unknown.
    pub duration_ms: Option<u64>,
    /// The call's own identity. Reconnect deduplication is by this id, so a
    /// re-listed page that repeats a call updates it instead of appending a
    /// second row for the same invocation.
    pub id: ToolCallWireId,
    pub name: String,
    pub state: DurableToolState,
    pub progress: Vec<grapt_api::wire::ToolProgressEntry>,
}

impl DurableTool {
    pub(crate) fn canonical_name(&self) -> &str {
        grapt_types::tool_lens::arguments::recorded_tool(&self.name)
    }

    fn raw_input(&self) -> &str {
        match &self.state {
            DurableToolState::Streaming { input }
            | DurableToolState::Running { input }
            | DurableToolState::Completed { input, .. }
            | DurableToolState::Error { input, .. } => input,
        }
    }

    /// A refused call can still identify its intended file or command. Only
    /// labels may use this fallback, never read cards or change previews.
    pub(crate) fn label_input(&self) -> Option<serde_json::Value> {
        self.recorded_input().or_else(|| {
            let raw: serde_json::Value = serde_json::from_str(self.raw_input()).ok()?;
            let fields = raw.as_object()?;
            use grapt_types::tool_lens::arguments::{google_v2_aliases, google_v2_spec};
            let tool = self.canonical_name();
            let (_, names) = google_v2_spec(tool, true, true);
            let mut labels = serde_json::Map::new();
            for key in ["path", "command", "pattern", "description"] {
                let aliases = names
                    .iter()
                    .chain(google_v2_aliases(tool))
                    .filter_map(|&(name, wire)| (name == key).then_some(wire));
                if let Some(text) = std::iter::once(key)
                    .chain(aliases)
                    .find_map(|name| fields.get(name)?.as_str())
                {
                    labels.insert(key.into(), text.into());
                }
            }
            Some(serde_json::Value::Object(labels))
        })
    }

    /// History retains the raw wire object but has no separate lens pin.
    /// Resolve its fields against the recorded tool without altering detail.
    pub(crate) fn recorded_input(&self) -> Option<serde_json::Value> {
        use serde_json::{Map, Value};
        let fields: Map<String, Value> = serde_json::from_str(self.raw_input()).ok()?;
        grapt_types::tool_lens::arguments::recorded_arguments(
            None,
            &self.name,
            fields,
            Value::as_u64,
        )
        .map(Value::Object)
    }
}

/// Where a tool call had got to when the record was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurableToolState {
    /// Arguments still arriving; `input` is a partial string, not an object.
    Streaming {
        input: String,
    },
    Running {
        input: String,
    },
    Completed {
        input: String,
        output: String,
    },
    Error {
        input: String,
        error: DurableError,
        output: Option<String>,
    },
}

/// One durable message, as the re-list carries it.
#[derive(Debug, Clone, PartialEq)]
pub enum DurableMessage {
    Compaction {
        info: Compaction,
        text: String,
    },
    User {
        text: String,
    },
    SeatStartup {
        text: String,
    },
    /// A product-recorded synthetic input, never a human editor draft.
    Automated {
        text: String,
    },
    /// A `system` row, which carries the PRODUCT'S OWN explanation of what
    /// happened — including why an execution failed.
    ///
    /// Rendered rather than counted. Omitting it cost a user the sentence
    /// "Execution failed: The execution stopped before completing. Inspect the
    /// Session before retrying." at exactly the moment they needed it, which is
    /// the actionable error this client owes.
    System {
        text: String,
    },
    /// A command the person ran directly in the Session, outside any turn:
    /// the command, its kept output and how it ended, already composed.
    Shell {
        text: String,
    },
    /// A System row explicitly tagged as an execution failure by the service.
    ExecutionFailure {
        text: String,
    },
    /// A known-valid member of the frozen union whose PRESENTATION this client
    /// does not implement yet.
    ///
    /// It keeps its identity — the union tag — so the transcript can say what
    /// is there rather than leave a hole. This is NOT corrupt history: the row
    /// decoded, and the client simply cannot draw it. Those are different
    /// facts, and conflating them once disabled live streaming outright.
    Unsupported {
        kind: &'static str,
    },
    Assistant {
        items: Vec<MessageItem>,
        finish: Option<DurableFinish>,
        /// The durable structured error, when the record carries one.
        ///
        /// Decoded rather than dropped because it is the ONLY place durable
        /// truth can say an execution was interrupted: `finish` carries the
        /// PROVIDER finish vocabulary, which has no interrupted member and is
        /// not going to grow one, since an interrupt is not a provider finish.
        /// A client that read only `finish` reported every interrupted turn as
        /// a failure the moment it reconciled.
        error: Option<DurableError>,
        /// Token accounting, when the durable record carries it.
        ///
        /// `tokens` is OPTIONAL on the frozen assistant message, and an
        /// interrupted turn really does have none. Absent stays absent: a
        /// rebuilt transcript that showed `in 0 out 0` for a turn nobody
        /// measured would be inventing an observation.
        usage: Option<(u64, u64)>,
        cache: Box<crate::cache::CacheUsage>,
        footer: Option<Box<AssistantFooter>>,
    },
}

/// Build one real user message.
pub fn user_message(
    id: &str,
    text: &str,
) -> Result<grapt_api::wire::SessionMessageInfoDto, WireError> {
    use grapt_api::wire::{
        SessionMessageInfoDto, SessionMessageUserDto, SessionMessageUserDtoTime,
        SessionMessageUserDtoType,
    };
    let message_id = WireId::parse(id.to_owned()).ok_or_else(|| WireError::Invalid {
        what: "message id",
        value: id.to_owned(),
    })?;
    let time = SessionMessageUserDtoTime::new(Required::new(finite(1_700_000_000_000.0)?));
    Ok(SessionMessageInfoDto::User(Box::new(
        SessionMessageUserDto::new(
            Required::new(SessionMessageUserDtoType::User),
            Required::new(message_id),
            Optional::absent(),
            Required::new(time),
            Required::new(dto_string(text)?),
            Optional::absent(),
            Optional::absent(),
        ),
    )))
}

/// Read one tool call into the shape the transcript renders.
///
/// The arguments are kept as the JSON the record carried rather than being
/// reformatted: they are what the user was asked to approve, and a client that
/// paraphrased them would be showing something other than the thing that ran.
fn decode_tool(
    tool: &grapt_api::wire::SessionMessageAssistantToolDto,
) -> Result<DurableTool, WireError> {
    use grapt_api::wire::SessionMessageAssistantToolDtoState as S;

    // Use the DTO's serializer, as the wire and `form_fields` do.
    // Serialization failure must not become `{}`: that would falsely claim
    // the user approved a call without arguments.
    let open = |value: &grapt_api::wire::ToolInputObject| -> Result<String, WireError> {
        serde_json::to_string(value).map_err(|_| WireError::Invalid {
            what: "tool arguments",
            value: "unserialisable".to_owned(),
        })
    };
    let content = |items: &[grapt_api::wire::ToolContentDto]| {
        let mut out = String::new();
        for item in items {
            if !out.is_empty() {
                out.push('\n');
            }
            match item {
                grapt_api::wire::ToolContentDto::TextContent(text) => {
                    out.push_str(text.text().get().as_str())
                }
                grapt_api::wire::ToolContentDto::FileContent(file) => {
                    let safe = |text: &str| {
                        text.chars()
                            .take(96)
                            .filter(|c| c.is_alphanumeric() || " ._-+/()".contains(*c))
                            .collect::<String>()
                    };
                    out.push_str("attachment ");
                    out.push_str(&safe(file.mime().get().as_str()));
                    if let Some(name) = file.name().as_value() {
                        let name = name.as_str().rsplit(['/', '\\']).next().unwrap_or_default();
                        out.push(' ');
                        out.push_str(&safe(name));
                    }
                }
            }
        }
        out
    };

    let state = match tool.state().get() {
        S::Streaming(streaming) => DurableToolState::Streaming {
            input: streaming.input().get().as_str().to_owned(),
        },
        S::Running(running) => DurableToolState::Running {
            input: open(running.input().get())?,
        },
        S::Completed(completed) => DurableToolState::Completed {
            input: open(completed.input().get())?,
            output: content(completed.content().get().as_slice()),
        },
        S::Error(error) => DurableToolState::Error {
            input: open(error.input().get())?,
            error: DurableError {
                kind: error.error().get().kind().get().as_str().to_owned(),
                message: error.error().get().message().get().as_str().to_owned(),
            },
            output: error
                .content()
                .as_present()
                .map(|items| content(items.as_slice())),
        },
    };
    let metadata = match tool.state().get() {
        S::Streaming(_) => None,
        S::Running(value) => Some(value.metadata().get()),
        S::Completed(value) => value.metadata().as_present(),
        S::Error(value) => value.metadata().as_present(),
    };
    let progress = metadata
        .map(serde_json::to_value)
        .transpose()
        .map_err(|_| WireError::Invalid {
            what: "tool progress",
            value: "unserialisable".to_owned(),
        })?
        .and_then(|mut value| value.get_mut("toolCalls").map(serde_json::Value::take))
        .map(|calls| {
            serde_json::from_value::<grapt_api::wire::ToolProgressMetadata>(
                serde_json::json!({"toolCalls": calls}),
            )
        })
        .transpose()
        .map_err(|_| WireError::Invalid {
            what: "tool progress",
            value: "malformed or oversized".to_owned(),
        })?
        .map(|value| value.calls().to_vec())
        .unwrap_or_default();
    Ok(DurableTool {
        duration_ms: tool_time::decode(tool.time().get())?,
        id: tool.id().get().clone(),
        name: tool.name().get().as_str().to_owned(),
        state,
        progress,
    })
}

/// Build one tool content item from the shape the transcript holds.
///
/// The inverse of `decode_tool`, so a witness can encode MIXED content —
/// `[text, tool, text]` — through the real codec and prove the order survives.
/// Without it the only tool a test could build was a message containing nothing
/// else, which is exactly the shape that hid the reordering defect.
fn tool_content_item(
    tool: &DurableTool,
) -> Result<grapt_api::wire::SessionMessageAssistantDtoContentItem, WireError> {
    use grapt_api::wire::{
        SessionMessageAssistantDtoContentItem, SessionMessageAssistantToolDto,
        SessionMessageAssistantToolDtoType,
    };
    let state = tool_state_dto(&tool.state)?;
    Ok(SessionMessageAssistantDtoContentItem::Tool(Box::new(
        SessionMessageAssistantToolDto {
            kind: Required::new(SessionMessageAssistantToolDtoType::Tool),
            id: Required::new(tool.id.clone()),
            name: Required::new(dto_string(&tool.name)?),
            executed: Optional::absent(),
            provider_state: Optional::absent(),
            provider_result_state: Optional::absent(),
            state: Required::new(state),
            time: Required::new(tool_time::encode(tool.duration_ms)?),
        },
    )))
}

fn tool_state_dto(
    state: &DurableToolState,
) -> Result<grapt_api::wire::SessionMessageAssistantToolDtoState, WireError> {
    use grapt_api::wire::{
        OpenObject, SessionMessageAssistantToolDtoState, SessionMessageToolStateCompletedDto,
        SessionMessageToolStateCompletedDtoStatus, SessionMessageToolStateErrorDto,
        SessionMessageToolStateErrorDtoStatus, SessionMessageToolStateRunningDto,
        SessionMessageToolStateRunningDtoStatus, SessionMessageToolStateStreamingDto,
        SessionMessageToolStateStreamingDtoStatus, SessionStructuredErrorDto, ToolContentDto,
        ToolTextContentDto, ToolTextContentDtoType,
    };
    let object = |text: &str| -> Result<grapt_api::wire::ToolInputObject, WireError> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|_| WireError::Invalid {
                what: "tool input",
                value: text.to_owned(),
            })?;
        serde_json::from_value(value).map_err(|_| WireError::Invalid {
            what: "tool input",
            value: text.to_owned(),
        })
    };
    let empty = || -> Result<OpenObject, WireError> {
        serde_json::from_slice(b"{}").map_err(|error| WireError::Invalid {
            what: "open object",
            value: error.to_string(),
        })
    };
    let text_content = |text: &str| -> Result<BoundedVec<ToolContentDto, 256>, WireError> {
        BoundedVec::try_new(vec![ToolContentDto::TextContent(Box::new(
            ToolTextContentDto::new(
                Required::new(ToolTextContentDtoType::Text),
                Required::new(dto_string(text)?),
            ),
        ))])
        .map_err(|reason| WireError::Invalid {
            what: "tool content",
            value: reason.to_owned(),
        })
    };
    Ok(match state {
        DurableToolState::Streaming { input } => SessionMessageAssistantToolDtoState::Streaming(
            Box::new(SessionMessageToolStateStreamingDto::new(
                Required::new(SessionMessageToolStateStreamingDtoStatus::Streaming),
                Required::new(dto_string(input)?),
            )),
        ),
        DurableToolState::Running { input } => SessionMessageAssistantToolDtoState::Running(
            Box::new(SessionMessageToolStateRunningDto::new(
                Required::new(SessionMessageToolStateRunningDtoStatus::Running),
                Required::new(object(input)?),
                Required::new(empty()?),
            )),
        ),
        DurableToolState::Completed { input, output } => {
            SessionMessageAssistantToolDtoState::Completed(Box::new(
                SessionMessageToolStateCompletedDto::new(
                    Required::new(SessionMessageToolStateCompletedDtoStatus::Completed),
                    Required::new(object(input)?),
                    Required::new(text_content(output)?),
                    Optional::absent(),
                ),
            ))
        }
        DurableToolState::Error {
            input,
            error,
            output,
        } => SessionMessageAssistantToolDtoState::Error(Box::new(
            SessionMessageToolStateErrorDto::new(
                Required::new(SessionMessageToolStateErrorDtoStatus::Error),
                Required::new(object(input)?),
                Required::new(SessionStructuredErrorDto::new(
                    Required::new(dto_string(&error.kind)?),
                    Required::new(dto_string(&error.message)?),
                )),
                match output {
                    Some(output) => Optional::present(text_content(output)?),
                    None => Optional::absent(),
                },
                Optional::absent(),
            ),
        )),
    })
}

/// Which model a session's subagents run as, as the wire answers it.
///
/// `Some(row)` is an explicit selection. `None` is the contract's NULL, which
/// means subagents INHERIT the agent's model — a real answer, not a missing
/// one. A client that rendered both as blank would be reporting "nobody said"
/// where the product said "the default".
pub fn decode_subagent_model(bytes: &[u8]) -> Result<Option<ModelRow>, WireError> {
    use grapt_api::wire::SessionSubagentModelResponseDto;
    let dto: SessionSubagentModelResponseDto = decode_page(bytes, limits()?)?;
    Ok(dto.data().as_value().map(super::catalogs::model_ref_row))
}

pub fn encode_messages(
    rows: Vec<grapt_api::wire::SessionMessageInfoDto>,
    next: Option<&str>,
) -> Result<Vec<u8>, WireError> {
    use grapt_api::wire::{SessionMessagesResponseDto, SessionMessagesResponseDtoCursor};
    let data = BoundedVec::try_new(rows).map_err(|reason| WireError::Invalid {
        what: "message page",
        value: reason.to_owned(),
    })?;
    // The cursor is an OFFER to page, not a claim that there is more. The real
    // product offers one on every first page, including a page that carried the
    // whole history, so a producer that only offered one when it had truly
    // withheld something would be teaching a client to read the cursor in a way
    // the product contradicts.
    let next = match next {
        Some(cursor) => OptionalNullable::value(dto_string(cursor)?),
        None => OptionalNullable::absent(),
    };
    let cursor = SessionMessagesResponseDtoCursor::new(OptionalNullable::absent(), next);
    let dto = SessionMessagesResponseDto::new(Required::new(data), Required::new(cursor));
    Ok(encode_page(&dto, limits()?)?)
}

/// A durable row's identity. Every member of the frozen union carries one,
/// and a member added later is a compile error here.
pub fn row_id(row: &grapt_api::wire::SessionMessageInfoDto) -> MessageWireId {
    use grapt_api::wire::{SessionMessageCompactionDto as C, SessionMessageInfoDto as Row};
    match row {
        Row::AgentSelected(row) => row.id().get().clone(),
        Row::ModelSelected(row) => row.id().get().clone(),
        Row::User(row) => row.id().get().clone(),
        Row::Synthetic(row) => row.id().get().clone(),
        Row::System(row) => row.id().get().clone(),
        Row::Skill(row) => row.id().get().clone(),
        Row::Shell(row) => row.id().get().clone(),
        Row::Assistant(row) => row.id().get().clone(),
        Row::Compaction(row) => match row.as_ref() {
            C::Running(row) => row.id().get().clone(),
            C::Completed(row) => row.id().get().clone(),
            C::Failed(row) => row.id().get().clone(),
        },
    }
}

impl DurableMessage {
    pub fn cache_usage(&self) -> Option<crate::cache::CacheUsage> {
        match self {
            Self::Assistant {
                cache,
                finish,
                error,
                ..
            } if cache.context.is_some()
                || cache.input.is_some()
                || cache.read.is_some()
                || error.is_some()
                || matches!(finish, Some(value) if *value != DurableFinish::Unknown) =>
            {
                Some(**cache)
            }
            _ => None,
        }
    }
}
