use super::catalog::*;
use super::prelude::*;
use super::session_state::{SessionStateDto, SessionStateErrorDto};

#[path = "session/compaction.rs"]
mod compaction;
#[path = "session/messages.rs"]
mod messages;
#[path = "session/pending.rs"]
mod pending;

pub use compaction::*;
pub use messages::*;
pub use pending::*;
bounded_id! { pub struct PartIdDto }
bounded_id! { pub struct ShellIdDto => "sh_" }

// Empty or absent body preserves latest-point fork compatibility.
closed_object! { pub struct SessionForkRequestDto => "inline:session-fork-request" {
    optional through_seq: NonNegativeU64 => "throughSeq",
    optional before_message_id: WireId<grapt_types::MessageId> => "beforeMessageID",
} }

closed_object! { pub struct SideQuestionRequestDto => "inline:side-question-request" {
    required prompt: DtoString => "prompt",
} }
closed_object! { pub struct SideQuestionResponseDto => "inline:side-question-response" {
    required text: DtoString => "text",
} }

closed_object! {
    pub struct SessionInfoDtoFork => "inline:SessionInfoDtoFork" {
        required session_id: WireId<grapt_types::SessionId> => "sessionID",
        optional message_id: WireId<grapt_types::MessageId> => "messageID",
    }
}

closed_object! {
    pub struct SessionInfoDtoTime => "inline:SessionInfoDtoTime" {
        // Unreadable lifecycle metadata leaves the creation time unknown.
        optional created: FiniteF64 => "created",
        required updated: FiniteF64 => "updated",
        optional archived: FiniteF64 => "archived",
    }
}

string_enum! {
    pub enum SessionInfoDtoMetricsState {
        ExceedsBound => "exceeds-bound",
    }
}

// Accepted deviation (compat/openapi/DEVIATIONS.md, SC-HIST-01): present only
// when the Session's lifetime metrics read refuses at its bound, in which case
// `tokens` is absent rather than a truncated total.
closed_object! {
    pub struct SessionInfoDtoMetrics => "inline:SessionInfoDtoMetrics" {
        required state: SessionInfoDtoMetricsState => "state",
        required rows: NonNegativeU64 => "rows",
        required bytes: NonNegativeU64 => "bytes",
    }
}

string_enum! {
    pub enum SessionInfoDtoCostStatus {
        CatalogApiEstimate => "catalog-api-estimate",
        CatalogApiSubtotal => "catalog-api-subtotal",
        Unavailable => "unavailable",
        Unreadable => "unreadable",
        KnownNonbillable => "known-nonbillable",
    }
}

string_enum! {
    pub enum SessionInfoDtoMetadataStatus {
        Unavailable => "unavailable",
        Quarantined => "quarantined",
    }
}

string_enum! { pub enum SessionModeDto { Plan => "plan", Implement => "implement" } }

closed_object! {
    named pub struct SessionInfoDto => "Session.Info" {
        required id: WireId<grapt_types::SessionId> => "id",
        optional parent_id: WireId<grapt_types::SessionId> => "parentID",
        optional fork: SessionInfoDtoFork => "fork",
        required project_id: WireId<grapt_types::ProjectId> => "projectID",
        optional agent: WireId<grapt_types::AgentId> => "agent",
        optional preset: DtoString => "preset",
        optional mode: SessionModeDto => "mode",
        optional model: ModelRefDto => "model",
        // Absent is unknown. costStatus labels catalog estimates separately
        // from an independently known nonbillable zero.
        optional cost: MoneyUSDDto => "cost",
        optional cost_status: SessionInfoDtoCostStatus => "costStatus",
        optional tokens: TokenUsageInfoDto => "tokens",
        required time: SessionInfoDtoTime => "time",
        required title: DtoString => "title",
        required location: LocationRefDto => "location",
        optional subpath: DtoString => "subpath",
        optional revert: SessionRevertDto => "revert",
        optional metrics: SessionInfoDtoMetrics => "metrics",
        optional state: SessionStateDto => "state",
        optional state_error: SessionStateErrorDto => "stateError",
        optional metadata_status: SessionInfoDtoMetadataStatus => "metadataStatus",
    }
}

tagged_union! {
    pub enum SessionMessageInfoDto => "Session.Message.Info", tag "type" {
        AgentSelected(SessionMessageAgentSelectedDto) => "agent-switched",
        ModelSelected(SessionMessageModelSelectedDto) => "model-switched",
        User(SessionMessageUserDto) => "user",
        Synthetic(SessionMessageSyntheticDto) => "synthetic",
        System(SessionMessageSystemDto) => "system",
        Skill(SessionMessageSkillDto) => "skill",
        Shell(SessionMessageShellDto) => "shell",
        Assistant(SessionMessageAssistantDto) => "assistant",
        Compaction(SessionMessageCompactionDto) => "compaction",
    }
}

closed_object! {
    pub struct SessionRevertDto => "Session.Revert" {
        required message_id: WireId<grapt_types::MessageId> => "messageID",
        optional part_id: PartIdDto => "partID",
        optional snapshot: DtoString => "snapshot",
        optional files: BoundedVec<FileDiffInfoDto, MAX_PROMPT_FILES> => "files",
    }
}

closed_object! {
    pub struct SessionStructuredErrorDto => "Session.StructuredError" {
        required kind: DtoString => "type",
        required message: DtoString => "message",
    }
}

string_enum! {
    pub enum SessionActiveDtoType {
        Running => "running",
    }
}

closed_object! {
    pub struct SessionActiveDto => "SessionActive" {
        required kind: SessionActiveDtoType => "type",
        optional_nullable(grapt_schema::tri_state_ledger::WireSessionActiveExecutionId) execution_id: WireId<grapt_types::ExecutionId> => "executionID",
        optional state: SessionStateDto => "state",
        optional state_error: SessionStateErrorDto => "stateError",
        // Whether a shell command of the Session is alive. Without an execution
        // the Session is parked on it and is woken when it ends.
        optional command_running: bool => "commandRunning",
        // The execution is awaiting provider I/O or a bounded retry delay.
        optional provider_waiting: bool => "providerWaiting",
        // The background result that opened the turn, while no user input has
        // joined it.
        optional woken_by: WireId<grapt_types::MessageId> => "wokenBy",
    }
}

closed_object! {
    pub struct SessionMessagesResponseDtoCursor => "inline:SessionMessagesResponseDtoCursor" {
        optional_nullable(grapt_schema::tri_state_ledger::WireSessionMessagesCursorPrevious) previous: DtoString => "previous",
        optional_nullable(grapt_schema::tri_state_ledger::WireSessionMessagesCursorNext) next: DtoString => "next",
    }
}

closed_object! {
    pub struct SessionMessagesResponseDto => "SessionMessagesResponse" {
        required data: BoundedVec<SessionMessageInfoDto, MAX_MESSAGE_ROWS> => "data",
        required cursor: SessionMessagesResponseDtoCursor => "cursor",
    }
}

closed_object! {
    pub struct SessionMessageResponseDto => "SessionMessageResponse" {
        required data: SessionMessageInfoDto => "data",
    }
}

string_enum! {
    pub enum MessageNotFoundErrorDtoTag {
        MessageNotFoundError => "MessageNotFoundError",
    }
}

closed_object! {
    pub struct MessageNotFoundErrorDto => "MessageNotFoundError" {
        required tag: MessageNotFoundErrorDtoTag => "_tag",
        required session_id: WireId<grapt_types::SessionId> => "sessionID",
        required message_id: WireId<grapt_types::MessageId> => "messageID",
        required message: DtoString => "message",
    }
}

string_enum! {
    pub enum SessionNotFoundErrorDtoTag {
        SessionNotFoundError => "SessionNotFoundError",
    }
}

closed_object! {
    pub struct SessionNotFoundErrorDto => "SessionNotFoundError" {
        required tag: SessionNotFoundErrorDtoTag => "_tag",
        required session_id: WireId<grapt_types::SessionId> => "sessionID",
        required message: DtoString => "message",
    }
}

closed_object! {
    pub struct SessionsResponseDtoCursor => "inline:SessionsResponseDtoCursor" {
        optional_nullable(grapt_schema::tri_state_ledger::WireSessionsCursorPrevious) previous: DtoString => "previous",
        optional_nullable(grapt_schema::tri_state_ledger::WireSessionsCursorNext) next: DtoString => "next",
    }
}

closed_object! {
    pub struct SessionsResponseDto => "SessionsResponse" {
        required data: BoundedVec<SessionInfoDto, MAX_SESSION_ROWS> => "data",
        required cursor: SessionsResponseDtoCursor => "cursor",
    }
}

closed_object! {
    pub struct TokenUsageInfoDtoCache => "inline:TokenUsageInfoDtoCache" {
        required read: FiniteF64 => "read",
        required write: FiniteF64 => "write",
    }
}

closed_object! {
    pub struct TokenUsageInfoDto => "TokenUsage.Info" {
        required input: FiniteF64 => "input",
        required output: FiniteF64 => "output",
        required reasoning: FiniteF64 => "reasoning",
        required cache: TokenUsageInfoDtoCache => "cache",
    }
}

closed_object! {
    pub struct TokenUsageObservationDto => "TokenUsage.Observation" {
        optional input_total: SafeTokenCount => "inputTotal",
        optional input_fresh: SafeTokenCount => "inputFresh",
        optional output: SafeTokenCount => "output",
        optional reasoning: SafeTokenCount => "reasoning",
        optional cache_read: SafeTokenCount => "cacheRead",
        optional cache_write: SafeTokenCount => "cacheWrite",
        optional total: SafeTokenCount => "total",
    }
}

tagged_union! {
    pub enum ToolContentDto => "Tool.Content", tag "type" {
        TextContent(ToolTextContentDto) => "text",
        FileContent(ToolFileContentDto) => "file",
    }
}

string_enum! {
    pub enum ToolFileContentDtoType {
        File => "file",
    }
}

closed_object! {
    pub struct ToolFileContentDto => "Tool.FileContent" {
        required kind: ToolFileContentDtoType => "type",
        required uri: DtoString => "uri",
        required mime: DtoString => "mime",
        optional_nullable(grapt_schema::tri_state_ledger::WireToolFileContentName) name: DtoString => "name",
    }
}

string_enum! {
    pub enum ToolTextContentDtoType {
        Text => "text",
    }
}

closed_object! {
    pub struct ToolTextContentDto => "Tool.TextContent" {
        required kind: ToolTextContentDtoType => "type",
        required text: DtoString => "text",
    }
}

string_enum! {
    pub enum UnauthorizedErrorDtoTag {
        UnauthorizedError => "UnauthorizedError",
    }
}

closed_object! {
    pub struct UnauthorizedErrorDto => "UnauthorizedError" {
        required tag: UnauthorizedErrorDtoTag => "_tag",
        required message: DtoString => "message",
    }
}

string_enum! {
    pub enum UnknownErrorDtoTag {
        UnknownError => "UnknownError",
    }
}

closed_object! {
    pub struct UnknownErrorDto => "UnknownError" {
        required tag: UnknownErrorDtoTag => "_tag",
        required message: DtoString => "message",
        optional_nullable(grapt_schema::tri_state_ledger::WireUnknownErrorRef) reference: DtoString => "ref",
    }
}
