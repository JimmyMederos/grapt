//! Typed, bounded advisory SSE decoding.

pub use grapt_client::api::AdvisoryError;
use std::collections::BTreeMap;

use grapt_types::SessionId;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::{CliLimits, CursorRecord};

const MAX_EVENT_ID_BYTES: usize = 1_024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdvisoryDurable {
    #[serde(rename = "aggregateID")]
    aggregate_id: String,
    seq: u64,
    version: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AdvisoryEvent {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    created: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    durable: Option<AdvisoryDurable>,
    data: BTreeMap<String, Value>,
    #[serde(skip)]
    session: Option<SessionId>,
    #[serde(skip)]
    canonical: Vec<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireEvent {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    #[serde(default)]
    created: Presence<f64>,
    #[serde(default)]
    durable: Presence<WireDurable>,
    data: BTreeMap<String, Value>,
    #[serde(default)]
    location: Presence<WireLocation>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireLocation {
    directory: String,
    #[serde(default, rename = "workspaceID")]
    workspace: Presence<String>,
}

impl WireLocation {
    fn validate(&self) -> Result<(), AdvisoryError> {
        use grapt_types::{LocationRef, Platform, WorkspaceId};
        if self.directory.len() > 65_536 {
            return Err(AdvisoryError::EventEnvelope);
        }
        let workspace = match &self.workspace {
            Presence::Missing => None,
            Presence::Value(value) if value.len() <= 256 => {
                Some(WorkspaceId::new(value.as_str()).ok_or(AdvisoryError::EventEnvelope)?)
            }
            _ => return Err(AdvisoryError::EventEnvelope),
        };
        // A remote server's location can use either platform's path syntax.
        LocationRef::on(Platform::Posix, &self.directory, workspace.clone())
            .or_else(|_| LocationRef::on(Platform::Windows, &self.directory, workspace))
            .map(|_| ())
            .map_err(|_| AdvisoryError::EventEnvelope)
    }
}

#[derive(Debug, Default)]
enum Presence<T> {
    #[default]
    Missing,
    Null,
    Value(T),
}

impl<'de, T> Deserialize<'de> for Presence<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<T>::deserialize(deserializer).map(|value| value.map_or(Self::Null, Self::Value))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireDurable {
    #[serde(rename = "aggregateID")]
    aggregate_id: String,
    seq: u64,
    version: u8,
}

impl AdvisoryEvent {
    pub fn decode_sse(frame: &[u8], limits: CliLimits) -> Result<Self, AdvisoryError> {
        let data = frame_data(frame, limits)?;
        let wire: WireEvent =
            serde_json::from_str(data).map_err(|_| AdvisoryError::EventEnvelope)?;
        // Scoped catalog hints use the same closed envelope. Validate its
        // optional location before the unknown-kind skip below.
        match &wire.location {
            Presence::Missing => {}
            Presence::Value(location) => location.validate()?,
            Presence::Null => return Err(AdvisoryError::EventEnvelope),
        }
        if wire.id.is_empty()
            || wire.id.len() > MAX_EVENT_ID_BYTES
            || wire.id.chars().any(char::is_whitespace)
        {
            return Err(AdvisoryError::EventIdentity);
        }
        let durable_kind = is_durable_kind(&wire.kind)?;
        let (created, durable) = match (wire.kind.as_str(), wire.created, wire.durable) {
            ("server.connected", Presence::Missing, Presence::Missing) => (None, None),
            (_, Presence::Value(created), Presence::Value(durable)) if durable_kind => (
                Some(created),
                Some(AdvisoryDurable {
                    aggregate_id: durable.aggregate_id,
                    seq: durable.seq,
                    version: durable.version,
                }),
            ),
            (_, Presence::Value(created), Presence::Missing) if !durable_kind => {
                (Some(created), None)
            }
            _ => return Err(AdvisoryError::DurableReference),
        };
        if created.is_some_and(|value| !value.is_finite()) {
            return Err(AdvisoryError::DurableReference);
        }
        if durable.as_ref().is_some_and(|reference| {
            reference.aggregate_id.is_empty()
                || reference.aggregate_id.len() > 256
                || !valid_durable_version(&wire.kind, reference.version)
        }) {
            return Err(AdvisoryError::DurableReference);
        }
        let session_value = wire
            .data
            .get("sessionID")
            .or_else(|| wire.data.get("form").and_then(|form| form.get("sessionID")));
        let session = session_value
            .map(|value| {
                value
                    .as_str()
                    .ok_or(AdvisoryError::SessionIdentity)?
                    .parse::<SessionId>()
                    .map_err(|_| AdvisoryError::SessionIdentity)
            })
            .transpose()?;
        // Global notices carry no Session; every other kind carries exactly
        // one. The web-search notice is global (`WebSearchUpdatedData` is
        // empty on the wire).
        let global = matches!(wire.kind.as_str(), "server.connected" | "websearch.updated");
        if global == session.is_some() {
            return Err(AdvisoryError::SessionIdentity);
        }
        Ok(Self {
            kind: wire.kind,
            id: wire.id,
            created,
            durable,
            data: wire.data,
            session,
            canonical: data.as_bytes().to_vec(),
        })
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn session_id(&self) -> Option<&SessionId> {
        self.session.as_ref()
    }

    pub(crate) fn data(&self) -> &BTreeMap<String, Value> {
        &self.data
    }

    /// Whether this live advisory event witnesses active streaming progress
    /// that resets quiet-poll and reconnect bounds without masking stalled
    /// sessions: non-empty text/reasoning deltas, live tool progress, or a
    /// live-only `session.progress` pulse (never reconnect-hydrated
    /// `session.status`).
    pub(crate) fn is_live_progress(&self) -> bool {
        match self.kind.as_str() {
            "session.reasoning.delta" | "session.text.delta" => self
                .data
                .get("delta")
                .and_then(Value::as_str)
                .is_some_and(|delta| !delta.is_empty()),
            "session.tool.progress" | "session.progress" => true,
            _ => false,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "session.execution.succeeded"
                | "session.execution.failed"
                | "session.execution.interrupted"
        )
    }

    /// Whether durable history must be read again: after an event that
    /// carries a durable reference, and after each stream handshake, which
    /// opens a gap whose events were never seen. Live kinds (deltas, tool
    /// progress, usage, status) arrive per chunk and change no durable
    /// history; relisting for each would cost two full reads per chunk.
    pub fn requires_durable_relist(&self) -> bool {
        self.durable.is_some() || self.kind == "server.connected"
    }

    pub fn cursor_record(&self) -> Result<Option<CursorRecord>, AdvisoryError> {
        self.durable
            .as_ref()
            .map(|reference| {
                CursorRecord::try_new(self.id.clone(), reference.seq, self.canonical.clone())
                    .map_err(|_| AdvisoryError::DurableReference)
            })
            .transpose()
    }
}

/// Whether `frame` is only SSE comment lines, such as the service's idle
/// `: keepalive`: a liveness signal that carries no event.
pub(crate) fn is_comment_frame(frame: &[u8]) -> bool {
    !frame.is_empty()
        && frame
            .split(|byte| *byte == b'\n')
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
            .all(|line| line.first() == Some(&b':'))
}

fn frame_data(frame: &[u8], limits: CliLimits) -> Result<&str, AdvisoryError> {
    let maximum = limits.values().sse_frame_bytes;
    if frame.is_empty() || frame.len() > maximum {
        return Err(AdvisoryError::FrameBound { maximum });
    }
    let text = core::str::from_utf8(frame).map_err(|_| AdvisoryError::FrameEnvelope)?;
    let mut event_line = None;
    let mut data_line = None;
    for raw in text.trim_end_matches(['\r', '\n']).split('\n') {
        let line = raw.trim_end_matches('\r');
        if line.starts_with(':') {
            // An SSE comment (the service's keepalive) carries no field.
            continue;
        } else if let Some(value) = line.strip_prefix("event: ") {
            if event_line.replace(value).is_some() {
                return Err(AdvisoryError::FrameEnvelope);
            }
        } else if let Some(value) = line.strip_prefix("data: ") {
            if data_line.replace(value).is_some() {
                return Err(AdvisoryError::FrameEnvelope);
            }
        } else {
            return Err(AdvisoryError::FrameEnvelope);
        }
    }
    if event_line != Some("message") {
        return Err(AdvisoryError::FrameEnvelope);
    }
    data_line.ok_or(AdvisoryError::FrameEnvelope)
}

fn is_durable_kind(kind: &str) -> Result<bool, AdvisoryError> {
    Ok(match kind {
        "server.connected"
        | "session.reasoning.delta"
        | "session.text.delta"
        | "session.usage.updated"
        | "session.tool.progress"
        | "session.progress"
        // The ephemeral quiescence notice; a retry status witnesses that the
        // service discarded an attempt.
        | "session.status"
        | "websearch.updated" => false,
        "permission.asked"
        | "permission.replied"
        | "form.created"
        | "form.replied"
        | "form.cancelled"
        | "form.suspended"
        | "session.model.selected"
        | "session.agent.selected"
        | "session.subagent-model.selected"
        | "session.subagent-model.cleared"
        | "session.input.admitted"
        | "session.input.promoted"
        | "session.step.started"
        | "session.reasoning.started"
        | "session.reasoning.ended"
        | "session.text.started"
        | "session.text.ended"
        | "session.tool.input.started"
        | "session.tool.called"
        | "session.tool.success"
        | "session.tool.failed"
        | "session.execution.started"
        | "session.execution.succeeded"
        | "session.execution.failed"
        | "session.execution.interrupted"
        // Published whenever any compaction commits, automatic or
        // requested; refusing it ended every ACP turn that compacted.
        | "session.compaction.ended" => true,
        _ => return Err(AdvisoryError::EventKind),
    })
}

fn valid_durable_version(kind: &str, version: u8) -> bool {
    match kind {
        // Session forms use version 1 and global forms use version 2.
        "form.created" | "form.replied" | "form.cancelled" | "form.suspended" => {
            matches!(version, 1 | 2)
        }
        "permission.asked"
        | "permission.replied"
        | "session.tool.success"
        | "session.tool.failed" => version == 2,
        "session.model.selected"
        | "session.agent.selected"
        | "session.subagent-model.selected"
        | "session.subagent-model.cleared"
        | "session.input.admitted"
        | "session.input.promoted"
        | "session.step.started"
        | "session.reasoning.started"
        | "session.reasoning.ended"
        | "session.text.started"
        | "session.text.ended"
        | "session.tool.input.started"
        | "session.tool.called"
        | "session.execution.started"
        | "session.execution.succeeded"
        | "session.execution.failed"
        | "session.execution.interrupted"
        | "session.compaction.ended" => version == 1,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(payload: &str) -> Result<AdvisoryEvent, AdvisoryError> {
        let frame = format!("event: message\ndata: {payload}\n\n");
        AdvisoryEvent::decode_sse(frame.as_bytes(), CliLimits::production())
    }

    fn assert_durable_versions(kind: &str, accepted: &[u8]) {
        for version in 0..=3 {
            let payload = serde_json::json!({
                "type": kind, "id": "evt_1", "created": 1,
                "durable": {"aggregateID": "ses_1", "seq": 1, "version": version},
                "data": {"sessionID": "ses_1"}
            });
            let decoded = parse(&payload.to_string()).map(|_| ());
            let expected = if accepted.contains(&version) {
                Ok(())
            } else {
                Err(AdvisoryError::DurableReference)
            };
            assert_eq!(decoded, expected, "{kind} version {version}");
        }
    }

    #[test]
    fn forms_accept_only_session_and_global_versions() {
        for kind in [
            "form.created",
            "form.replied",
            "form.cancelled",
            "form.suspended",
        ] {
            assert_durable_versions(kind, &[1, 2]);
        }
    }

    #[test]
    fn other_durable_events_keep_their_exact_versions() {
        for kind in [
            "permission.asked",
            "permission.replied",
            "session.tool.success",
            "session.tool.failed",
        ] {
            assert_durable_versions(kind, &[2]);
        }
        for kind in ["session.step.started", "session.compaction.ended"] {
            assert_durable_versions(kind, &[1]);
        }
    }

    #[test]
    fn live_progress_accepts_streaming_pulses_and_rejects_hydrated_status(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let reasoning = parse(
            r#"{"type":"session.reasoning.delta","id":"evt_1","created":1,"data":{"sessionID":"ses_1","messageID":"msg_1","ordinal":0,"delta":"x"}}"#,
        )?;
        let empty_reasoning = parse(
            r#"{"type":"session.reasoning.delta","id":"evt_2","created":1,"data":{"sessionID":"ses_1","messageID":"msg_1","ordinal":0,"delta":""}}"#,
        )?;
        let progress = parse(
            r#"{"type":"session.progress","id":"evt_3","created":1,"data":{"sessionID":"ses_1"}}"#,
        )?;
        let busy = parse(
            r#"{"type":"session.status","id":"evt_4","created":1,"data":{"sessionID":"ses_1","status":{"type":"busy"}}}"#,
        )?;
        let retry = parse(
            r#"{"type":"session.status","id":"evt_5","created":1,"data":{"sessionID":"ses_1","status":{"type":"retry","attempt":1,"message":"wait","next":2}}}"#,
        )?;
        let idle = parse(
            r#"{"type":"session.status","id":"evt_6","created":1,"data":{"sessionID":"ses_1","status":{"type":"idle"}}}"#,
        )?;
        let tool_progress = parse(
            r#"{"type":"session.tool.progress","id":"evt_7","created":1,"data":{"sessionID":"ses_1","messageID":"msg_1","callID":"call_1","metadata":{"calls":[]}}}"#,
        )?;
        assert!(reasoning.is_live_progress());
        assert!(!empty_reasoning.is_live_progress());
        assert!(progress.is_live_progress());
        assert!(tool_progress.is_live_progress());
        assert!(!busy.is_live_progress());
        assert!(!retry.is_live_progress());
        assert!(!idle.is_live_progress());
        Ok(())
    }
}
