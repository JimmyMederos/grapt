//! Execution lifecycle, usage, and compaction event payloads for the Dogfood-0 SSE stream.

use serde::Serialize;

use crate::wire::utf16_text::Utf16Text;
use crate::wire::{MoneyUSDDto, SessionStructuredErrorDto, TokenUsageInfoDto, WireId};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageUpdatedData {
    #[serde(rename = "sessionID")]
    session_id: WireId<grapt_types::SessionId>,
    cost: MoneyUSDDto,
    tokens: TokenUsageInfoDto,
}

impl UsageUpdatedData {
    pub fn new(
        session_id: WireId<grapt_types::SessionId>,
        cost: MoneyUSDDto,
        tokens: TokenUsageInfoDto,
    ) -> Self {
        Self {
            session_id,
            cost,
            tokens,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExecutionSucceededData {
    #[serde(rename = "sessionID")]
    session_id: WireId<grapt_types::SessionId>,
    #[serde(rename = "executionID", skip_serializing_if = "Option::is_none")]
    execution_id: Option<WireId<grapt_types::ExecutionId>>,
}

impl ExecutionSucceededData {
    pub fn new(
        session_id: WireId<grapt_types::SessionId>,
        execution_id: Option<WireId<grapt_types::ExecutionId>>,
    ) -> Self {
        Self {
            session_id,
            execution_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExecutionFailedData {
    #[serde(rename = "sessionID")]
    session_id: WireId<grapt_types::SessionId>,
    #[serde(rename = "executionID", skip_serializing_if = "Option::is_none")]
    execution_id: Option<WireId<grapt_types::ExecutionId>>,
    error: SessionStructuredErrorDto,
}

impl ExecutionFailedData {
    pub fn new(
        session_id: WireId<grapt_types::SessionId>,
        execution_id: Option<WireId<grapt_types::ExecutionId>>,
        error: SessionStructuredErrorDto,
    ) -> Self {
        Self {
            session_id,
            execution_id,
            error,
        }
    }
}

/// Why a compaction ran, as the frozen `session.compaction.*` events name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum CompactionReason {
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "manual")]
    Manual,
}

/// A committed compaction. `recent` is the frozen oracle's bounded recent
/// value for the compacted window: the tail of the serialized conversation
/// the walk keeps, published empty only on the summarize-recent branch (no
/// previous recent and no head). The product materializes it from the
/// committed lineage at publication and at replay, while the descriptor
/// itself retains history by reference.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CompactionEndedData {
    #[serde(rename = "sessionID")]
    session_id: WireId<grapt_types::SessionId>,
    reason: CompactionReason,
    text: String,
    recent: Utf16Text,
}

impl CompactionEndedData {
    pub fn new(
        session_id: WireId<grapt_types::SessionId>,
        reason: CompactionReason,
        text: String,
        recent: Utf16Text,
    ) -> Self {
        Self {
            session_id,
            reason,
            text,
            recent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum InterruptReason {
    #[serde(rename = "user")]
    User,
    #[serde(rename = "shutdown")]
    Shutdown,
    #[serde(rename = "serve-window-expired")]
    ServeWindowExpired,
    #[serde(rename = "time-limit")]
    TimeLimit,
    #[serde(rename = "superseded")]
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExecutionInterruptedData {
    #[serde(rename = "sessionID")]
    session_id: WireId<grapt_types::SessionId>,
    #[serde(rename = "executionID", skip_serializing_if = "Option::is_none")]
    execution_id: Option<WireId<grapt_types::ExecutionId>>,
    reason: InterruptReason,
}

impl ExecutionInterruptedData {
    pub fn new(
        session_id: WireId<grapt_types::SessionId>,
        execution_id: Option<WireId<grapt_types::ExecutionId>>,
        reason: InterruptReason,
    ) -> Self {
        Self {
            session_id,
            execution_id,
            reason,
        }
    }
}
