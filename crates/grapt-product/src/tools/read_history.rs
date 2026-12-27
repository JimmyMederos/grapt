//! Read the caller's public conversation through the existing application routes.
use super::*;
use grapt_api::wire::WireId;

pub(crate) use crate::application::tool_seam::ReadHistoryRequest as Request;
pub(super) use grapt_extensions::tool_names::READ_HISTORY_TOOL as TOOL;
pub(super) const DESCRIPTION: &str =
    "Messages: {} lists; cursor pages; message reads JSON at offset=nextOffset. max_bytes caps listing JSON or one message chunk (512–8192).";

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Arguments {
    pub(super) message: Option<NonEmptyString>,
    pub(super) cursor: Option<NonEmptyString>,
    pub(super) offset: Option<u64>,
    pub(super) max_bytes: Option<u64>,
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
                "offset":{"type":["integer","null"],"minimum":0,"description":"Byte offset inside the message; null when listing."},
                "max_bytes":{"type":["integer","null"],"minimum":0}
            },
            "required":[]}).to_string()
    }
}

pub(super) fn prepare(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, ReadHistoryError> {
    let args: Arguments = decode_tool_input(input)?;
    let max_bytes = args
        .max_bytes
        .map(usize::try_from)
        .transpose()
        .map_err(ReadHistoryError::MaxBytesTooLarge)?;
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
            Request::Message {
                id,
                offset,
                max_bytes,
                // Filled in by `run` from the seam's target-scoped live body limits.
                active_target: None,
                live_body_limit: None,
            }
        }
        None => {
            if args.offset.is_some() {
                return Err(ReadHistoryError::OffsetWithoutMessage);
            }
            let cursor = args.cursor.map(NonEmptyString::into_inner);
            if cursor.as_ref().is_some_and(|cursor| cursor.len() > 1024) {
                return Err(ReadHistoryError::CursorTooLong);
            }
            Request::List { cursor, max_bytes }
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
    // A live limit learned by this execution's active target applies
    // immediately; the reader falls back to durable records only when
    // no live limit has been recorded yet.
    let request = match request {
        Request::Message {
            id,
            offset,
            max_bytes,
            ..
        } => {
            let (active_target, live_body_limit) = seam.active_body_limit(session);
            Request::Message {
                id,
                offset,
                max_bytes,
                active_target,
                live_body_limit,
            }
        }
        request => request,
    };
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
    #[error("history max_bytes is too large")]
    MaxBytesTooLarge(#[source] std::num::TryFromIntError),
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
        let capped =
            serde_json::json!({"message":"msg_1","cursor":null,"offset":0,"max_bytes":512});
        let input = BoundedToolInput::new(capped.to_string().into_bytes())
            .map_err(|error| error.to_string())?;
        let prepared = prepare(Path::new("."), &input).map_err(|error| error.to_string())?;
        assert!(matches!(
            prepared.target,
            EffectTarget::ReadHistory(Request::Message {
                max_bytes: Some(512),
                ..
            })
        ));
        let uncapped =
            serde_json::json!({"message":"msg_1","cursor":null,"offset":null,"max_bytes":null});
        let input = BoundedToolInput::new(uncapped.to_string().into_bytes())
            .map_err(|error| error.to_string())?;
        let prepared = prepare(Path::new("."), &input).map_err(|error| error.to_string())?;
        assert!(matches!(
            prepared.target,
            EffectTarget::ReadHistory(Request::Message {
                max_bytes: None,
                ..
            })
        ));
        assert!(
            prepare(
                Path::new("."),
                &BoundedToolInput::new(
                    serde_json::json!({"cursor":null,"offset":0})
                        .to_string()
                        .into_bytes()
                )
                .map_err(|error| error.to_string())?
            )
            .is_err(),
            "offset without a message was accepted"
        );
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

    #[test]
    fn all_null_listing_skips_large_payloads_and_keeps_cursor(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use serde_json::{json, Value};
        let root = tempfile::tempdir()?;
        let database = root.path().join("history.sqlite3");
        let (app, _driver) = crate::application::test_provider::open(
            root.path(),
            grapt_store::EventStore::open(&database, "history")?,
            &crate::production::tests::projection_target()?,
            crate::application::event_hub()?,
            crate::plugin_runtime::PluginRuntime::empty(),
        )?;
        let session = app.create_session_record(&grapt_session::SessionSeed::new(
            app.catalog_snapshot().project.clone(),
            root.path().to_str().ok_or("workspace")?.to_owned(),
            "history listing",
        )?)?;
        let list = |cursor: Value,
                    max_bytes: Option<usize>|
         -> Result<Value, Box<dyn std::error::Error>> {
            let input = BoundedToolInput::new(serde_json::to_vec(&json!({
                "message":null,"cursor":cursor,"offset":null,"max_bytes":max_bytes
            }))?)?;
            let EffectTarget::ReadHistory(request) = prepare(root.path(), &input)?.target else {
                return Err("expected history".into());
            };
            let bytes = read(&app, &session, request)?;
            assert!(max_bytes.is_none_or(|cap| bytes.len() <= cap));
            Ok(serde_json::from_slice(&bytes)?)
        };
        assert_eq!(
            list(Value::Null, None)?,
            json!({"messages":[],"next_cursor":null})
        );
        let conn = rusqlite::Connection::open(database)?;
        for index in 1..=17 {
            let id = format!("msg_listing_{index}");
            conn.execute("INSERT INTO event (id,aggregate_family,aggregate_id,seq,created,type,data,writer_epoch)
                VALUES (?1,'session',?2,?3,?3,'session.input.admitted.1',?4,1)",
                rusqlite::params![format!("evt_listing_{index}"),session.as_str(),100+index,json!({"inputID":id}).to_string()])?;
            conn.execute(
                "INSERT INTO session_message (id,session_id,type,text,delivery,seq)
                VALUES (?1,?2,'user',printf('%.*c',?3,'X'),'queue',?4)",
                rusqlite::params![
                    id,
                    session.as_str(),
                    if index >= 15 { 3 * 1024 * 1024 } else { 1 },
                    200 + index
                ],
            )?;
        }
        for (index, metadata) in [(13, "[]"), (12, "42"), (11, "{}"), (10, "null")] {
            conn.execute(
                "UPDATE session_message SET type='synthetic',metadata_json=?1 WHERE id=?2",
                (metadata, format!("msg_listing_{index}")),
            )?;
        }
        let page = list(Value::Null, None)?;
        assert_eq!(page["messages"].as_array().ok_or("messages")?.len(), 16);
        assert_eq!(
            page["messages"][0],
            json!({"type":"system","id":"msg_listing_17","time":{"created":0.0}})
        );
        for index in [4, 5, 7] {
            assert_eq!(page["messages"][index]["type"], "system");
            assert_eq!(page["messages"][index]["time"], json!({"created":0.0}));
        }
        assert_eq!(page["messages"][6]["type"], "synthetic");
        for index in [0, 3, 4, 5, 6, 7] {
            let header = &page["messages"][index];
            let message = Request::Message {
                id: header["id"].as_str().ok_or("id")?.parse()?,
                offset: 0,
                max_bytes: None,
                active_target: None,
                live_body_limit: None,
            };
            let chunk: Value = serde_json::from_slice(&read(&app, &session, message)?)?;
            let public: Value = serde_json::from_str(chunk["text"].as_str().ok_or("text")?)?;
            for field in ["id", "type", "time"] {
                assert_eq!(header[field], public["data"][field]);
            }
        }
        assert!(page.to_string().len() < 2048);
        assert_eq!(list(Value::Null, Some(8180))?, page);
        let small = list(Value::Null, Some(512))?;
        let count = small["messages"].as_array().ok_or("messages")?.len();
        assert!((1..16).contains(&count));
        let resumed = list(small["next_cursor"].clone(), Some(512))?;
        assert_eq!(resumed["messages"][0], page["messages"][count]);
        assert!(list(Value::Null, Some(1)).is_err());
        let next = list(page["next_cursor"].clone(), None)?;
        assert_eq!(next["messages"][0]["id"], "msg_listing_1");
        assert!(list(json!("invalid"), None).is_err());
        Ok(())
    }
}
