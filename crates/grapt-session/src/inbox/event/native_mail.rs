//! Strict native wake state facts; authority transitions belong to admission.
use grapt_types::{EventId, SessionId};
use serde_json::Value;

pub(in crate::inbox) struct NativeMailState {
    pub(in crate::inbox) session_id: SessionId,
    pub(in crate::inbox) held: bool,
    pub(in crate::inbox) human_resumed: bool,
    pub(in crate::inbox) target: Option<EventId>,
    pub(in crate::inbox) binding: Option<String>,
}

pub(in crate::inbox) fn decode_state(data: &Value) -> Result<NativeMailState, &'static str> {
    let object = data.as_object().ok_or("invalid native mail state")?;
    if object.len() != 5 {
        return Err("invalid native mail state fields");
    }
    let session_id = data
        .get("sessionID")
        .and_then(Value::as_str)
        .ok_or("invalid native mail session")?;
    let session_id: SessionId = session_id
        .parse()
        .map_err(|_| "invalid native mail session")?;
    let held = data
        .get("held")
        .and_then(Value::as_bool)
        .ok_or("invalid native mail pause")?;
    let human_resumed = data
        .get("humanResume")
        .and_then(Value::as_bool)
        .ok_or("invalid native mail resume")?;
    if held && human_resumed {
        return Err("contradictory native mail pause");
    }
    let target = match data.get("target") {
        Some(Value::Null) => None,
        Some(Value::String(value)) => {
            Some(value.parse().map_err(|_| "invalid native mail target")?)
        }
        _ => return Err("invalid native mail target"),
    };
    let binding = match data.get("binding") {
        Some(Value::Null) => None,
        Some(Value::String(value))
            if target.is_some()
                && value.len() == 64
                && value.bytes().all(|c| c.is_ascii_hexdigit()) =>
        {
            Some(value.clone())
        }
        _ => return Err("invalid native mail target binding"),
    };
    Ok(NativeMailState {
        session_id,
        held,
        human_resumed,
        target,
        binding,
    })
}

pub(in crate::inbox) fn validate_state(data: &Value) -> Result<(), &'static str> {
    decode_state(data).map(|_| ())
}
