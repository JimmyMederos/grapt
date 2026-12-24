//! Ephemeral session-status event payloads for the Dogfood-0 SSE stream.

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::wire::dto::NonNegativeU64;
use crate::wire::WireId;

/// The retry affordance the frozen `session.status` offers while a provider
/// retry is in flight: what an operator can act on from the notice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionStatusAction {
    reason: String,
    provider: String,
    title: String,
    message: String,
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<String>,
    #[serde(
        default,
        rename = "queuePosition",
        skip_serializing_if = "Option::is_none"
    )]
    queue_position: Option<NonNegativeU64>,
}

impl SessionStatusAction {
    pub fn reason(&self) -> &str {
        &self.reason
    }

    pub fn new(
        reason: String,
        provider: String,
        title: String,
        message: String,
        label: String,
        link: Option<String>,
    ) -> Self {
        Self {
            reason,
            provider,
            title,
            message,
            label,
            link,
            queue_position: None,
        }
    }

    /// Volatile transport FIFO position; absent for ordinary provider retries.
    pub fn with_queue_position(mut self, position: NonNegativeU64) -> Self {
        self.queue_position = Some(position);
        self
    }
}

/// The quiescence state the frozen `session.status` event reports for one
/// session: idle, busy, or a provider retry in flight.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SessionStatusInfo {
    Idle,
    Busy,
    Retry {
        attempt: NonNegativeU64,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        action: Option<SessionStatusAction>,
        next: NonNegativeU64,
    },
}

impl<'de> Deserialize<'de> for SessionStatusInfo {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        /// `deny_unknown_fields` is not honored by serde for internally
        /// tagged enums, so the frozen `additionalProperties: false` contract
        /// is enforced field by field: idle and busy carry no other field,
        /// and retry carries exactly attempt, message, next and optional
        /// action.
        struct StatusInfoVisitor;

        impl<'de> Visitor<'de> for StatusInfoVisitor {
            type Value = SessionStatusInfo;

            fn expecting(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                formatter.write_str("an object with a \"type\" field of idle, busy or retry")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut kind: Option<&'static str> = None;
                let mut attempt: Option<NonNegativeU64> = None;
                let mut message: Option<String> = None;
                let mut action: Option<SessionStatusAction> = None;
                let mut next: Option<NonNegativeU64> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => {
                            if kind.is_some() {
                                return Err(serde::de::Error::duplicate_field("type"));
                            }
                            let raw = map.next_value::<String>()?;
                            kind = match raw.as_str() {
                                "idle" => Some("idle"),
                                "busy" => Some("busy"),
                                "retry" => Some("retry"),
                                other => {
                                    return Err(serde::de::Error::unknown_variant(
                                        other,
                                        &["idle", "busy", "retry"],
                                    ))
                                }
                            };
                        }
                        "attempt" => {
                            if attempt.is_some() {
                                return Err(serde::de::Error::duplicate_field("attempt"));
                            }
                            attempt = Some(map.next_value()?);
                        }
                        "message" => {
                            if message.is_some() {
                                return Err(serde::de::Error::duplicate_field("message"));
                            }
                            message = Some(map.next_value()?);
                        }
                        "action" => {
                            if action.is_some() {
                                return Err(serde::de::Error::duplicate_field("action"));
                            }
                            action = Some(map.next_value()?);
                        }
                        "next" => {
                            if next.is_some() {
                                return Err(serde::de::Error::duplicate_field("next"));
                            }
                            next = Some(map.next_value()?);
                        }
                        other => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                            return Err(serde::de::Error::unknown_field(
                                other,
                                &["type", "attempt", "message", "action", "next"],
                            ));
                        }
                    }
                }
                let Some(kind) = kind else {
                    return Err(serde::de::Error::missing_field("type"));
                };
                match kind {
                    "idle" | "busy" => {
                        if attempt.is_some()
                            || message.is_some()
                            || action.is_some()
                            || next.is_some()
                        {
                            return Err(serde::de::Error::custom(format!(
                                "session.status {kind} carries no other field"
                            )));
                        }
                        Ok(if kind == "idle" {
                            SessionStatusInfo::Idle
                        } else {
                            SessionStatusInfo::Busy
                        })
                    }
                    "retry" => Ok(SessionStatusInfo::Retry {
                        attempt: attempt
                            .ok_or_else(|| serde::de::Error::missing_field("attempt"))?,
                        message: message
                            .ok_or_else(|| serde::de::Error::missing_field("message"))?,
                        action,
                        next: next.ok_or_else(|| serde::de::Error::missing_field("next"))?,
                    }),
                    _ => unreachable!("kind matched above"),
                }
            }
        }

        deserializer.deserialize_map(StatusInfoVisitor)
    }
}

impl SessionStatusInfo {
    pub const fn idle() -> Self {
        Self::Idle
    }

    pub const fn busy() -> Self {
        Self::Busy
    }

    pub fn retry(
        attempt: NonNegativeU64,
        message: String,
        action: Option<SessionStatusAction>,
        next: NonNegativeU64,
    ) -> Self {
        Self::Retry {
            attempt,
            message,
            action,
            next,
        }
    }
}

/// Optional advisory detail; quiescence remains owned by `status.type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatusPhase {
    Compacting,
}

/// The oracle's ephemeral `session.status` notice: one session's last-known
/// quiescence state, never durable.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionStatusData {
    #[serde(rename = "sessionID")]
    session_id: WireId<grapt_types::SessionId>,
    status: SessionStatusInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<SessionStatusPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<crate::wire::SessionStateDto>,
    /// The Session waits for a command it left running: a stop ends it, even
    /// where the status is idle.
    #[serde(rename = "commandRunning", skip_serializing_if = "std::ops::Not::not")]
    command_running: bool,
}

impl SessionStatusData {
    pub fn new(session_id: WireId<grapt_types::SessionId>, status: SessionStatusInfo) -> Self {
        Self {
            session_id,
            status,
            phase: None,
            state: None,
            command_running: false,
        }
    }
    pub fn with_command_running(mut self, command_running: bool) -> Self {
        self.command_running = command_running;
        self
    }
    pub fn with_phase(mut self, phase: Option<SessionStatusPhase>) -> Self {
        self.phase = phase;
        self
    }
    pub fn with_state(mut self, state: crate::wire::SessionStateDto) -> Self {
        self.state = Some(state);
        self
    }
}
