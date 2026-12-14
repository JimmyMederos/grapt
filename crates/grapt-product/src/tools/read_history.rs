//! Read the caller's public conversation through the existing application routes.
use super::*;
use grapt_api::wire::WireId;

pub(crate) use crate::application::tool_seam::ReadHistoryRequest as Request;
pub(super) use grapt_extensions::tool_names::READ_HISTORY_TOOL as TOOL;
pub(super) const DESCRIPTION: &str =
    "Messages: {} lists; cursor pages; message reads JSON at offset=nextOffset.";

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Arguments {
    pub(super) message: Option<NonEmptyString>,
    pub(super) cursor: Option<NonEmptyString>,
    pub(super) offset: Option<u64>,
}

impl ToolArguments for Arguments {
    const TOOL_NAME: &'static str = TOOL;

    fn provider_schema() -> String {
        // Responses strict mode requires every published property, so each
        // field must accept null; null means omitted, never an empty ID.
        serde_json::json!({"type":"object","additionalProperties":false,
            "properties":{
                "message":{"type":["string","null"],"minLength":1,"description":"Message ID to fetch; null when listing."},
                "cursor":{"type":["string","null"],"minLength":1,"description":"Listing page token; null when fetching a message."},
                "offset":{"type":["integer","null"],"minimum":0,"description":"Byte offset inside the message; null when listing."}
            },
            "required":[]}).to_string()
    }
}

pub(super) fn prepare(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, ReadHistoryError> {
    let args: Arguments = decode_tool_input(input)?;
    let request = match args.message {
        Some(message) => {
            if args.cursor.is_some() {
                return Err(ReadHistoryError::MessageAndCursor);
            }
            let id = WireId::<MessageId>::parse(message.into_inner())
                .ok_or(ReadHistoryError::MessageId)?
                .into_inner();
            let offset = usize::try_from(args.offset.unwrap_or(0))
                .map_err(ReadHistoryError::OffsetTooLarge)?;
            Request::Message { id, offset }
        }
        None => {
            if args.offset.is_some() {
                return Err(ReadHistoryError::OffsetWithoutMessage);
            }
            let cursor = args.cursor.map(NonEmptyString::into_inner);
            if cursor.as_ref().is_some_and(|cursor| cursor.len() > 1024) {
                return Err(ReadHistoryError::CursorTooLong);
            }
            Request::List { cursor }
        }
    };
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        target: EffectTarget::ReadHistory(request),
        // Conversation recovery obeys the existing session-history permission,
        // including an explicit configured denial of history.
        action: HISTORY_TOOL.into(),
        resource: "this session's public conversation".into(),
    })
}

pub(super) fn run(
    seam: &crate::application::tool_seam::ChildSeam,
    session: &SessionId,
    request: Request,
) -> Result<Vec<u8>, ReadHistoryError> {
    let port = seam
        .port()
        .ok_or(ReadHistoryError::ApplicationUnavailable)?;
    port.read_history(session, request)
        .map_err(ReadHistoryError::Port)
}

#[cfg(test)]
pub(crate) fn read(
    app: &crate::application::ServerApplication,
    session: &SessionId,
    request: Request,
) -> Result<Vec<u8>, crate::history::read_tool::ReadToolError> {
    crate::history::read_tool::read(app, session, request)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadHistoryError {
    #[error("read_history message and cursor are mutually exclusive")]
    MessageAndCursor,
    #[error("invalid history message identity")]
    MessageId,
    #[error("read_history offset requires message")]
    OffsetWithoutMessage,
    #[error("history cursor exceeds its bound")]
    CursorTooLong,
    #[error("the history application is unavailable")]
    ApplicationUnavailable,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("history offset is too large")]
    OffsetTooLarge(#[source] std::num::TryFromIntError),
    #[error("{0}")]
    Port(#[from] crate::application::tool_seam::ToolPortError),
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_mode_null_fill_reaches_the_single_message_fetch() -> Result<(), String> {
        let mut schema: serde_json::Value = serde_json::from_str(&Arguments::provider_schema())
            .map_err(|error| error.to_string())?;
        for keyword in ["anyOf", "oneOf", "allOf"] {
            assert!(schema.get(keyword).is_none());
        }
        // The hosted Responses route forces every published property; null
        // must mean omitted, never an invented ID or a refused pair.
        schema["required"] = serde_json::json!(["message", "cursor", "offset"]);
        for (value, fetches) in [
            (
                serde_json::json!({"message":null,"cursor":null,"offset":null}),
                false,
            ),
            (
                serde_json::json!({"message":"msg_1","cursor":null,"offset":0}),
                true,
            ),
        ] {
            schema::validate(
                &schema.to_string(),
                &serde_json::to_vec(&value).map_err(|error| error.to_string())?,
            )?;
            let input = BoundedToolInput::new(value.to_string().into_bytes())
                .map_err(|error| error.to_string())?;
            let prepared = prepare(Path::new("."), &input).map_err(|error| error.to_string())?;
            assert_eq!(
                matches!(
                    prepared.target,
                    EffectTarget::ReadHistory(Request::Message { .. })
                ),
                fetches,
                "{value}"
            );
        }
        let both = serde_json::json!({"message":"msg_1","cursor":"tok","offset":null});
        let input = BoundedToolInput::new(both.to_string().into_bytes())
            .map_err(|error| error.to_string())?;
        assert_eq!(
            prepare(Path::new("."), &input)
                .err()
                .map(|error| error.to_string()),
            Some("read_history message and cursor are mutually exclusive".to_owned())
        );
        Ok(())
    }
}
