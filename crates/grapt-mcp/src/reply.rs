//! Reply correlation precedes payload handling; private error data survives decoding.
use crate::{
    elicitation::{ElicitationError, UrlRequirements},
    McpBounds, McpProtocolError, RequestId,
};
use serde_json::Value;

/// Bounded by the incoming frame; never formatted into diagnostics or model results.
#[derive(Clone, PartialEq, Eq)]
pub struct ServerErrorData(Value);

impl ServerErrorData {
    pub fn as_value(&self) -> &Value {
        &self.0
    }
}

impl std::fmt::Debug for ServerErrorData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ServerErrorData([private])")
    }
}

/// Decode a reply only after validating its exact client-owned correlation ID.
pub fn decode_reply(
    bounds: McpBounds,
    expected: RequestId,
    frame: impl crate::incoming::FrameSource,
) -> Result<Value, McpProtocolError> {
    let mut object = crate::incoming::into_bounded_object(bounds, frame)?;
    match object.get("jsonrpc").and_then(Value::as_str) {
        Some("2.0") => {}
        other => {
            return Err(McpProtocolError::WrongVersion(
                other.unwrap_or_default().to_owned(),
            ))
        }
    }
    let replied = object
        .get("id")
        .and_then(Value::as_u64)
        .ok_or(McpProtocolError::UnusableId)?;
    if replied != expected.value() {
        return Err(McpProtocolError::CorrelationMismatch {
            expected: expected.value(),
            replied,
        });
    }
    match (object.remove("result"), object.remove("error")) {
        (Some(_), Some(_)) => Err(McpProtocolError::BothResultAndError),
        (None, None) => Err(McpProtocolError::NeitherResultNorError),
        (None, Some(mut error)) => {
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
            if code == -32042 {
                // Never expose this error's message or URL material through Display.
                let requirements = error
                    .get("data")
                    .ok_or(ElicitationError::MissingRequirements)
                    .and_then(UrlRequirements::parse)
                    .map_err(McpProtocolError::InvalidUrlElicitationRequired)?;
                return Err(McpProtocolError::UrlElicitationRequired(requirements));
            }
            let message = match error
                .as_object_mut()
                .and_then(|fields| fields.remove("message"))
            {
                Some(Value::String(message)) => message,
                _ => "the server gave no message".to_owned(),
            };
            let data = error
                .as_object_mut()
                .and_then(|fields| fields.remove("data"))
                .map(ServerErrorData);
            Err(McpProtocolError::ServerError {
                code,
                message,
                data,
            })
        }
        (Some(result), None) => Ok(result),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{initialize_request_with_elicitation, RequestSequence};
    use serde_json::json;

    #[test]
    fn initialization_advertises_only_composed_modes_and_url_required_data_is_private(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bounds = McpBounds::conservative()?;
        let mut sequence = RequestSequence::new();
        for enabled in [false, true] {
            let request =
                initialize_request_with_elicitation(&mut sequence, bounds, "test", "1", enabled)?;
            let frame: Value = serde_json::from_slice(request.frame())?;
            assert_eq!(frame["params"]["protocolVersion"], "2025-11-25");
            assert_eq!(
                frame["params"]["capabilities"].get("elicitation").is_some(),
                enabled
            );
            if enabled {
                assert!(frame["params"]["capabilities"]["elicitation"]["url"].is_object());
            }
            let reply = json!({"jsonrpc":"2.0","id":request.id().value(),"error":{"code":-32042,"message":"secret URL","data":{"elicitations":[{"mode":"url","message":"Connect","url":"https://example.test/?secret=token","elicitationId":"external-9"}]}}});
            let error = decode_reply(bounds, request.id(), &serde_json::to_vec(&reply)?)
                .err()
                .ok_or("missing error")?;
            assert!(!error.to_string().contains("secret"));
            assert!(!format!("{error:?}").contains("secret"));
            let McpProtocolError::UrlElicitationRequired(requirements) = error else {
                return Err("wrong error".into());
            };
            assert_eq!(requirements.requests()[0].id().as_str(), "external-9");
            let reply = json!({"jsonrpc":"2.0","id":request.id().value(),"error":{"code":-32000,"message":"refused","data":{"private":"token"}}});
            let Err(McpProtocolError::ServerError {
                data: Some(data), ..
            }) = decode_reply(bounds, request.id(), &serde_json::to_vec(&reply)?)
            else {
                return Err("error data lost".into());
            };
            assert_eq!(data.as_value()["private"], "token");
        }
        Ok(())
    }
}
