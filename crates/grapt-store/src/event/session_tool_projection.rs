//! Durable companion fact recording the originating ToolLens and wire tool
//! name for a projected tool call alongside `session.tool.input.started.2`.
//!
//! `session.tool.input.started.2` always carries the canonical tool name so
//! permissions, hooks, TUI, ACP, and cleanup remain lens-agnostic. This
//! companion fact commits atomically in the same governed transaction whenever
//! a non-canonical lens or renamed wire tool is active, enabling exact
//! same-pin verbatim replay and safe cross-pin projection.

use grapt_types::tool_lens::LensPin;
use grapt_types::{MessageId, SessionId, ToolCallId, ToolDefinitionId};
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallProjection {
    pub session: SessionId,
    pub message: MessageId,
    pub call: ToolCallId,
    pub lens: LensPin,
    pub wire_tool: ToolDefinitionId,
    pub canonical: ToolDefinitionId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectionError;

impl core::fmt::Display for ProjectionError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("tool call projection has an invalid version, fields, lens pin, or identity")
    }
}

impl std::error::Error for ProjectionError {}

pub fn encode(projection: &ToolCallProjection) -> Value {
    json!({
        "sessionID": projection.session.as_str(),
        "assistantMessageID": projection.message.as_str(),
        "callID": projection.call.as_str(),
        "lens": projection.lens.wire_spelling(),
        "wireTool": projection.wire_tool.as_str(),
        "canonical": projection.canonical.as_str(),
    })
}

pub fn decode(version: u32, value: &Value) -> Result<ToolCallProjection, ProjectionError> {
    if version != 1 {
        return Err(ProjectionError);
    }
    let fields = value.as_object().ok_or(ProjectionError)?;
    if fields.len() != 6
        || fields.keys().any(|field| {
            !matches!(
                field.as_str(),
                "sessionID" | "assistantMessageID" | "callID" | "lens" | "wireTool" | "canonical"
            )
        })
    {
        return Err(ProjectionError);
    }
    let text = |field: &str| {
        fields
            .get(field)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .ok_or(ProjectionError)
    };
    Ok(ToolCallProjection {
        session: text("sessionID")?.parse().map_err(|_| ProjectionError)?,
        message: text("assistantMessageID")?
            .parse()
            .map_err(|_| ProjectionError)?,
        call: ToolCallId::new(text("callID")?).ok_or(ProjectionError)?,
        lens: text("lens")?.parse().map_err(|_| ProjectionError)?,
        wire_tool: ToolDefinitionId::new(text("wireTool")?).ok_or(ProjectionError)?,
        canonical: ToolDefinitionId::new(text("canonical")?).ok_or(ProjectionError)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_types::tool_lens::{HostShell, LensId, LensVersion};

    fn sample() -> Result<ToolCallProjection, Box<dyn std::error::Error>> {
        Ok(ToolCallProjection {
            session: "ses_proj_1".parse()?,
            message: "msg_proj_1".parse()?,
            call: ToolCallId::new("call_proj_1").ok_or("call")?,
            lens: LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh),
            wire_tool: ToolDefinitionId::new("Edit").ok_or("wire")?,
            canonical: ToolDefinitionId::new("edit").ok_or("canonical")?,
        })
    }

    #[test]
    fn tool_call_projection_round_trips_strictly() -> Result<(), Box<dyn std::error::Error>> {
        let projection = sample()?;
        let encoded = encode(&projection);
        assert_eq!(decode(1, &encoded)?, projection);
        assert_eq!(encoded["lens"], "anthropic@1+sh");
        assert_eq!(encoded["wireTool"], "Edit");
        assert_eq!(encoded["canonical"], "edit");
        Ok(())
    }

    #[test]
    fn tool_call_projection_rejects_bad_version_fields_and_values(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let projection = sample()?;
        let encoded = encode(&projection);
        assert!(decode(0, &encoded).is_err());
        assert!(decode(2, &encoded).is_err());
        assert!(decode(1, &json!(null)).is_err());
        assert!(decode(1, &json!([])).is_err());

        for field in [
            "sessionID",
            "assistantMessageID",
            "callID",
            "lens",
            "wireTool",
            "canonical",
        ] {
            let mut missing = encoded.clone();
            if let Some(obj) = missing.as_object_mut() {
                obj.remove(field);
            }
            assert!(
                decode(1, &missing).is_err(),
                "missing field {field} must fail"
            );

            let mut empty = encoded.clone();
            if let Some(obj) = empty.as_object_mut() {
                obj.insert(field.to_owned(), json!(""));
            }
            assert!(decode(1, &empty).is_err(), "empty field {field} must fail");
        }

        let mut extra = encoded.clone();
        if let Some(obj) = extra.as_object_mut() {
            obj.insert("extra".to_owned(), json!("nope"));
        }
        assert!(decode(1, &extra).is_err());

        let mut bad_lens = encoded.clone();
        if let Some(obj) = bad_lens.as_object_mut() {
            obj.insert("lens".to_owned(), json!("not-a-pin"));
        }
        assert!(decode(1, &bad_lens).is_err());

        let mut bad_session = encoded;
        if let Some(obj) = bad_session.as_object_mut() {
            obj.insert("sessionID".to_owned(), json!("not_a_session"));
        }
        assert!(decode(1, &bad_session).is_err());
        Ok(())
    }

    #[test]
    fn projection_error_implements_display_and_std_error() {
        let err = ProjectionError;
        let msg = err.to_string();
        assert!(msg.contains("tool call projection"));
        let dyn_err: &dyn std::error::Error = &err;
        assert_eq!(dyn_err.to_string(), msg);
    }
}
