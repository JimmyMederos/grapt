//! Server requests nested in a client exchange. Correlation spaces are directional.
use crate::{McpBounds, McpProtocolError};
use serde_json::{json, Map, Value};

mod private {
    use super::*;

    pub trait Sealed {
        fn into_bounded_object(
            self,
            bounds: McpBounds,
        ) -> Result<Map<String, Value>, McpProtocolError>;
    }

    impl Sealed for &[u8] {
        fn into_bounded_object(
            self,
            bounds: McpBounds,
        ) -> Result<Map<String, Value>, McpProtocolError> {
            parse_frame_object(bounds, self)
        }
    }

    impl Sealed for &Vec<u8> {
        fn into_bounded_object(
            self,
            bounds: McpBounds,
        ) -> Result<Map<String, Value>, McpProtocolError> {
            parse_frame_object(bounds, self.as_slice())
        }
    }

    impl<const N: usize> Sealed for &[u8; N] {
        fn into_bounded_object(
            self,
            bounds: McpBounds,
        ) -> Result<Map<String, Value>, McpProtocolError> {
            parse_frame_object(bounds, self.as_slice())
        }
    }

    impl Sealed for super::BoundedObject {
        fn into_bounded_object(
            self,
            _bounds: McpBounds,
        ) -> Result<Map<String, Value>, McpProtocolError> {
            Ok(self.0)
        }
    }
}

/// Crate-private parsed JSON-RPC object whose wire frame already passed [`McpBounds`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundedObject(pub(crate) Map<String, Value>);

/// Sealed input for bounded JSON-RPC frame decoding.
/// External callers may only pass raw byte slices (always checked against
/// [`McpBounds`]); crate-internal callers may pass a [`BoundedObject`] already
/// parsed through `parse_frame_object`.
pub trait FrameSource: private::Sealed {}

impl<T: private::Sealed> FrameSource for T {}

pub(crate) fn into_bounded_object(
    bounds: McpBounds,
    frame: impl FrameSource,
) -> Result<Map<String, Value>, McpProtocolError> {
    frame.into_bounded_object(bounds)
}

/// Single-pass classification of one bounded JSON-RPC frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IncomingFrame {
    Notification(Value),
    ServerRequest(ServerRequest),
    Reply(BoundedObject),
}

/// Validated server-owned correlation, preserved without numeric coercion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRequest {
    id: Value,
    method: String,
    params: Value,
}

impl ServerRequest {
    pub fn id(&self) -> &Value {
        &self.id
    }
    pub fn method(&self) -> &str {
        &self.method
    }
    pub fn params(&self) -> &Value {
        &self.params
    }

    pub fn result(&self, bounds: McpBounds, result: Value) -> Result<Vec<u8>, McpProtocolError> {
        encode(
            bounds,
            json!({"jsonrpc":"2.0", "id":self.id, "result":result}),
        )
    }

    pub fn error(
        &self,
        bounds: McpBounds,
        code: i64,
        message: &str,
    ) -> Result<Vec<u8>, McpProtocolError> {
        encode(
            bounds,
            json!({"jsonrpc":"2.0", "id":self.id, "error":{"code":code,"message":message}}),
        )
    }
}

pub(crate) fn parse_frame_object(
    bounds: McpBounds,
    frame: &[u8],
) -> Result<Map<String, Value>, McpProtocolError> {
    if frame.len() > bounds.max_frame_bytes() {
        return Err(McpProtocolError::FrameTooLarge {
            limit: bounds.max_frame_bytes(),
            offered: frame.len(),
        });
    }
    match serde_json::from_slice::<Value>(frame).map_err(McpProtocolError::json_error)? {
        Value::Object(object) => Ok(object),
        _ => Err(McpProtocolError::NotAnObject),
    }
}

/// Classify a bounded JSON-RPC frame in a single JSON parse pass.
pub(crate) fn classify_frame(
    bounds: McpBounds,
    frame: &[u8],
) -> Result<IncomingFrame, McpProtocolError> {
    let object = parse_frame_object(bounds, frame)?;
    if !object.contains_key("method") {
        return Ok(IncomingFrame::Reply(BoundedObject(object)));
    }
    if !object.contains_key("id") {
        return match notification(bounds, BoundedObject(object))? {
            Some(value) => Ok(IncomingFrame::Notification(value)),
            None => Err(McpProtocolError::Malformed(
                "invalid server notification".into(),
            )),
        };
    }
    match server_request(bounds, BoundedObject(object))? {
        Some(request) => Ok(IncomingFrame::ServerRequest(request)),
        None => Err(McpProtocolError::Malformed("server request method".into())),
    }
}

/// `None` leaves reply validation to the existing client-id decoder.
pub fn server_request(
    bounds: McpBounds,
    frame: impl FrameSource,
) -> Result<Option<ServerRequest>, McpProtocolError> {
    let mut object = into_bounded_object(bounds, frame)?;
    if !object.contains_key("method") {
        return Ok(None);
    }
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(McpProtocolError::WrongVersion("server request".into()));
    }
    if object.contains_key("result") || object.contains_key("error") {
        return Err(McpProtocolError::Malformed(
            "server request also carries a reply".into(),
        ));
    }
    let method = match object.remove("method") {
        Some(Value::String(s)) if !s.is_empty() && s.len() <= 128 => s,
        _ => return Err(McpProtocolError::Malformed("server request method".into())),
    };
    let id = match object.remove("id") {
        Some(Value::String(s)) if !s.is_empty() && s.len() <= 512 => Value::String(s),
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => Value::Number(n),
        _ => return Err(McpProtocolError::UnusableId),
    };
    let params = match object.remove("params") {
        None => Value::Object(Map::new()),
        Some(value) if value.is_object() => value,
        Some(_) => {
            return Err(McpProtocolError::Malformed(
                "server request parameters must be an object".into(),
            ))
        }
    };
    Ok(Some(ServerRequest { id, method, params }))
}

/// Validated notification. Unknown notification methods have no reply.
pub fn notification(
    bounds: McpBounds,
    frame: impl FrameSource,
) -> Result<Option<Value>, McpProtocolError> {
    let object = into_bounded_object(bounds, frame)?;
    if object.contains_key("id") || !object.contains_key("method") {
        return Ok(None);
    }
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || object.get("method").and_then(Value::as_str).is_none()
        || object.contains_key("result")
        || object.contains_key("error")
    {
        return Err(McpProtocolError::Malformed(
            "invalid server notification".into(),
        ));
    }
    Ok(Some(Value::Object(object)))
}

fn encode(bounds: McpBounds, value: Value) -> Result<Vec<u8>, McpProtocolError> {
    // Write through a capped sink: refused output cannot allocate beyond the frame bound.
    struct Frame {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl std::io::Write for Frame {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
                return Err(std::io::Error::other("MCP response exceeds frame bound"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut frame = Frame {
        bytes: Vec::new(),
        limit: bounds.max_frame_bytes(),
    };
    serde_json::to_writer(&mut frame, &value).map_err(McpProtocolError::json_error)?;
    Ok(frame.bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn server_id_space_preserves_string_and_signed_integer_ids(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bounds = McpBounds::conservative()?;
        for id in [json!("1"), json!(1), json!(-1)] {
            let frame = json!({"jsonrpc":"2.0","id":id,"method":"elicitation/create","params":{}});
            let request =
                server_request(bounds, &serde_json::to_vec(&frame)?)?.ok_or("request absent")?;
            let response: Value =
                serde_json::from_slice(&request.result(bounds, json!({"action":"cancel"}))?)?;
            assert_eq!(response["id"], id);
        }
        Ok(())
    }
    #[test]
    fn malformed_requests_cannot_be_treated_as_tool_replies(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bounds = McpBounds::conservative()?;
        for frame in [
            json!({"jsonrpc":"2.0","id":null,"method":"elicitation/create"}),
            json!({"jsonrpc":"2.0","id":1,"method":"elicitation/create","result":{}}),
            json!({"jsonrpc":"2.0","id":1.5,"method":"elicitation/create"}),
        ] {
            assert!(server_request(bounds, &serde_json::to_vec(&frame)?).is_err());
        }
        assert!(server_request(bounds, br#"{"jsonrpc":"2.0","id":1,"result":{}}"#)?.is_none());
        Ok(())
    }

    #[test]
    fn single_pass_classifier_distinguishes_replies_notifications_requests_and_errors(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bounds = McpBounds::conservative()?;
        let notif = classify_frame(
            bounds,
            br#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progress":1}}"#,
        )?;
        assert!(matches!(notif, IncomingFrame::Notification(v) if v["params"]["progress"] == 1));
        let req = classify_frame(
            bounds,
            br#"{"jsonrpc":"2.0","id":"srv-1","method":"ping","params":{"k":"v"}}"#,
        )?;
        assert!(
            matches!(req, IncomingFrame::ServerRequest(r) if r.method() == "ping" && r.params()["k"] == "v")
        );
        let IncomingFrame::Reply(reply) =
            classify_frame(bounds, br#"{"jsonrpc":"2.0","id":1,"result":{"ok":[1,2]}}"#)?
        else {
            return Err("expected reply".into());
        };
        let id = crate::RequestSequence::new().mint()?;
        assert_eq!(crate::decode_reply(bounds, id, reply)?, json!({"ok":[1,2]}));
        assert!(matches!(
            classify_frame(bounds, br#"{"jsonrpc":"1.0","method":"notifications/x"}"#),
            Err(McpProtocolError::Malformed(_))
        ));
        assert!(matches!(
            classify_frame(bounds, b"[]"),
            Err(McpProtocolError::NotAnObject)
        ));
        Ok(())
    }
}
