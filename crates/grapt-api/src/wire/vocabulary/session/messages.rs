use crate::wire::catalog::*;
use crate::wire::prelude::*;
use crate::wire::ToolInputObject;

use super::{
    SessionStructuredErrorDto, ShellIdDto, TokenUsageInfoDto, TokenUsageObservationDto,
    ToolContentDto,
};

closed_object! {
    pub struct SessionMessageAgentSelectedDtoTime => "inline:SessionMessageAgentSelectedDtoTime" {
        required created: FiniteF64 => "created",
    }
}

string_enum! {
    pub enum SessionMessageAgentSelectedDtoType {
        AgentSwitched => "agent-switched",
    }
}

closed_object! {
    pub struct SessionMessageAgentSelectedDto => "Session.Message.AgentSelected" {
        required kind: SessionMessageAgentSelectedDtoType => "type",
        required id: WireId<grapt_types::MessageId> => "id",
        optional metadata: OpenObject => "metadata",
        required time: SessionMessageAgentSelectedDtoTime => "time",
        required agent: WireId<grapt_types::AgentId> => "agent",
    }
}

closed_object! {
    pub struct SessionMessageAssistantDtoTime => "inline:SessionMessageAssistantDtoTime" {
        required created: FiniteF64 => "created",
        optional completed: FiniteF64 => "completed",
    }
}

string_enum! {
    pub enum SessionMessageAssistantDtoType {
        Assistant => "assistant",
    }
}

tagged_union! {
    pub enum SessionMessageAssistantDtoContentItem, tag "type" {
        Text(SessionMessageAssistantTextDto) => "text",
        Reasoning(SessionMessageAssistantReasoningDto) => "reasoning",
        Tool(SessionMessageAssistantToolDto) => "tool",
    }
}

closed_object! {
    pub struct SessionMessageAssistantDtoSnapshot => "inline:SessionMessageAssistantDtoSnapshot" {
        optional start: DtoString => "start",
        optional end: DtoString => "end",
        optional files: BoundedVec<DtoString, MAX_PROMPT_FILES> => "files",
    }
}

string_enum! {
    pub enum SessionMessageAssistantDtoFinish {
        Stop => "stop",
        Length => "length",
        ToolCalls => "tool-calls",
        ContentFilter => "content-filter",
        Error => "error",
        Unknown => "unknown",
    }
}

closed_object! {
    named pub struct SessionMessageAssistantDto => "Session.Message.Assistant" {
        required kind: SessionMessageAssistantDtoType => "type",
        required id: WireId<grapt_types::MessageId> => "id",
        optional metadata: OpenObject => "metadata",
        required time: SessionMessageAssistantDtoTime => "time",
        required agent: WireId<grapt_types::AgentId> => "agent",
        required model: ModelRefDto => "model",
        required content: BoundedVec<SessionMessageAssistantDtoContentItem, MAX_NESTED_ITEMS> => "content",
        optional snapshot: SessionMessageAssistantDtoSnapshot => "snapshot",
        optional finish: SessionMessageAssistantDtoFinish => "finish",
        optional cost: MoneyUSDDto => "cost",
        optional tokens: TokenUsageInfoDto => "tokens",
        optional observed_usage: TokenUsageObservationDto => "observedUsage",
        optional error: SessionStructuredErrorDto => "error",
        optional retry: SessionMessageAssistantRetryDto => "retry",
    }
}

string_enum! {
    pub enum SessionMessageAssistantReasoningDtoType {
        Reasoning => "reasoning",
    }
}

closed_object! {
    pub struct SessionMessageAssistantReasoningDtoTime => "inline:SessionMessageAssistantReasoningDtoTime" {
        required created: FiniteF64 => "created",
        optional completed: FiniteF64 => "completed",
    }
}

closed_object! {
    pub struct SessionMessageAssistantReasoningDto => "Session.Message.Assistant.Reasoning" {
        required kind: SessionMessageAssistantReasoningDtoType => "type",
        required text: DtoString => "text",
        optional state: SessionMessageProviderStateDto => "state",
        optional time: SessionMessageAssistantReasoningDtoTime => "time",
    }
}

closed_object! {
    pub struct SessionMessageAssistantRetryDto => "Session.Message.Assistant.Retry" {
        required attempt: PositiveU64 => "attempt",
        required at: FiniteF64 => "at",
        required error: SessionStructuredErrorDto => "error",
    }
}

string_enum! {
    pub enum SessionMessageAssistantTextDtoType {
        Text => "text",
    }
}

closed_object! {
    pub struct SessionMessageAssistantTextDto => "Session.Message.Assistant.Text" {
        required kind: SessionMessageAssistantTextDtoType => "type",
        required text: DtoString => "text",
        optional state: SessionMessageProviderStateDto => "state",
    }
}

string_enum! {
    pub enum SessionMessageAssistantToolDtoType {
        Tool => "tool",
    }
}

tagged_union! {
    pub enum SessionMessageAssistantToolDtoState, tag "status" {
        Streaming(SessionMessageToolStateStreamingDto) => "streaming",
        Running(SessionMessageToolStateRunningDto) => "running",
        Completed(SessionMessageToolStateCompletedDto) => "completed",
        Error(SessionMessageToolStateErrorDto) => "error",
    }
}

closed_object! {
    pub struct SessionMessageAssistantToolDtoTime => "inline:SessionMessageAssistantToolDtoTime" {
        required created: FiniteF64 => "created",
        optional ran: FiniteF64 => "ran",
        optional completed: FiniteF64 => "completed",
    }
}

closed_object! {
    named pub struct SessionMessageAssistantToolDto => "Session.Message.Assistant.Tool" {
        required kind: SessionMessageAssistantToolDtoType => "type",
        required id: WireId<grapt_types::ToolCallId> => "id",
        required name: DtoString => "name",
        optional executed: bool => "executed",
        optional provider_state: SessionMessageProviderStateDto => "providerState",
        optional provider_result_state: SessionMessageProviderStateDto => "providerResultState",
        required state: SessionMessageAssistantToolDtoState => "state",
        required time: SessionMessageAssistantToolDtoTime => "time",
    }
}

closed_object! {
    pub struct SessionMessageModelSelectedDtoTime => "inline:SessionMessageModelSelectedDtoTime" {
        required created: FiniteF64 => "created",
    }
}

string_enum! {
    pub enum SessionMessageModelSelectedDtoType {
        ModelSwitched => "model-switched",
    }
}

closed_object! {
    pub struct SessionMessageModelSelectedDto => "Session.Message.ModelSelected" {
        required kind: SessionMessageModelSelectedDtoType => "type",
        required id: WireId<grapt_types::MessageId> => "id",
        optional metadata: OpenObject => "metadata",
        required time: SessionMessageModelSelectedDtoTime => "time",
        required model: ModelRefDto => "model",
        optional previous: ModelRefDto => "previous",
    }
}

named_newtype! { pub struct SessionMessageProviderStateDto(OpenObject) => "Session.Message.ProviderState" }

closed_object! {
    pub struct SessionMessageShellDtoTime => "inline:SessionMessageShellDtoTime" {
        required created: FiniteF64 => "created",
        optional completed: FiniteF64 => "completed",
    }
}

string_enum! {
    pub enum SessionMessageShellDtoType {
        Shell => "shell",
    }
}

string_enum! {
    pub enum SessionMessageShellDtoStatus {
        Running => "running",
        Exited => "exited",
        Timeout => "timeout",
        Killed => "killed",
    }
}

pub type SessionMessageShellDtoExit = FiniteOrSentinelF64;

closed_object! {
    pub struct SessionMessageShellDtoOutput => "inline:SessionMessageShellDtoOutput" {
        required output: DtoString => "output",
        required cursor: NonNegativeU64 => "cursor",
        required size: NonNegativeU64 => "size",
        required truncated: bool => "truncated",
    }
}

closed_object! {
    named pub struct SessionMessageShellDto => "Session.Message.Shell" {
        required kind: SessionMessageShellDtoType => "type",
        required id: WireId<grapt_types::MessageId> => "id",
        optional metadata: OpenObject => "metadata",
        required time: SessionMessageShellDtoTime => "time",
        required shell_id: ShellIdDto => "shellID",
        required command: DtoString => "command",
        required status: SessionMessageShellDtoStatus => "status",
        optional exit: SessionMessageShellDtoExit => "exit",
        optional output: SessionMessageShellDtoOutput => "output",
    }
}

closed_object! {
    pub struct SessionMessageSkillDtoTime => "inline:SessionMessageSkillDtoTime" {
        required created: FiniteF64 => "created",
    }
}

string_enum! {
    pub enum SessionMessageSkillDtoType {
        Skill => "skill",
    }
}

closed_object! {
    pub struct SessionMessageSkillDto => "Session.Message.Skill" {
        required kind: SessionMessageSkillDtoType => "type",
        required id: WireId<grapt_types::MessageId> => "id",
        optional metadata: OpenObject => "metadata",
        required time: SessionMessageSkillDtoTime => "time",
        required skill: DtoString => "skill",
        required name: DtoString => "name",
        required text: DtoString => "text",
    }
}

closed_object! {
    pub struct SessionMessageSyntheticDtoTime => "inline:SessionMessageSyntheticDtoTime" {
        required created: FiniteF64 => "created",
    }
}

string_enum! {
    pub enum SessionMessageSyntheticDtoType {
        Synthetic => "synthetic",
    }
}

closed_object! {
    pub struct SessionMessageSyntheticDto => "Session.Message.Synthetic" {
        required kind: SessionMessageSyntheticDtoType => "type",
        required id: WireId<grapt_types::MessageId> => "id",
        optional metadata: OpenObject => "metadata",
        required time: SessionMessageSyntheticDtoTime => "time",
        required text: DtoString => "text",
        optional description: DtoString => "description",
    }
}

closed_object! {
    pub struct SessionMessageSystemDtoTime => "inline:SessionMessageSystemDtoTime" {
        required created: FiniteF64 => "created",
    }
}

string_enum! {
    pub enum SessionMessageSystemDtoType {
        System => "system",
    }
}

closed_object! {
    pub struct SessionMessageSystemDto => "Session.Message.System" {
        required kind: SessionMessageSystemDtoType => "type",
        required id: WireId<grapt_types::MessageId> => "id",
        optional metadata: OpenObject => "metadata",
        required time: SessionMessageSystemDtoTime => "time",
        required text: DtoString => "text",
    }
}

string_enum! {
    pub enum SessionMessageToolStateCompletedDtoStatus {
        Completed => "completed",
    }
}

closed_object! {
    pub struct SessionMessageToolStateCompletedDto => "Session.Message.ToolState.Completed" {
        required status: SessionMessageToolStateCompletedDtoStatus => "status",
        required input: ToolInputObject => "input",
        required content: BoundedVec<ToolContentDto, MAX_NESTED_ITEMS> => "content",
        optional metadata: OpenObject => "metadata",
    }
}

string_enum! {
    pub enum SessionMessageToolStateErrorDtoStatus {
        Error => "error",
    }
}

closed_object! {
    pub struct SessionMessageToolStateErrorDto => "Session.Message.ToolState.Error" {
        required status: SessionMessageToolStateErrorDtoStatus => "status",
        required input: ToolInputObject => "input",
        required error: SessionStructuredErrorDto => "error",
        optional content: BoundedVec<ToolContentDto, MAX_NESTED_ITEMS> => "content",
        optional metadata: OpenObject => "metadata",
    }
}

string_enum! {
    pub enum SessionMessageToolStateRunningDtoStatus {
        Running => "running",
    }
}

closed_object! {
    pub struct SessionMessageToolStateRunningDto => "Session.Message.ToolState.Running" {
        required status: SessionMessageToolStateRunningDtoStatus => "status",
        required input: ToolInputObject => "input",
        required metadata: OpenObject => "metadata",
    }
}

string_enum! {
    pub enum SessionMessageToolStateStreamingDtoStatus {
        Streaming => "streaming",
    }
}

closed_object! {
    pub struct SessionMessageToolStateStreamingDto => "Session.Message.ToolState.Streaming" {
        required status: SessionMessageToolStateStreamingDtoStatus => "status",
        required input: DtoString => "input",
    }
}

closed_object! {
    pub struct SessionMessageUserDtoTime => "inline:SessionMessageUserDtoTime" {
        required created: FiniteF64 => "created",
    }
}

string_enum! {
    pub enum SessionMessageUserDtoType {
        User => "user",
    }
}

closed_object! {
    pub struct SessionMessageUserDto => "Session.Message.User" {
        required kind: SessionMessageUserDtoType => "type",
        required id: WireId<grapt_types::MessageId> => "id",
        optional metadata: OpenObject => "metadata",
        required time: SessionMessageUserDtoTime => "time",
        required text: DtoString => "text",
        optional files: BoundedVec<PromptFileAttachmentDto, MAX_PROMPT_FILES> => "files",
        optional agents: BoundedVec<PromptAgentAttachmentDto, MAX_PROMPT_AGENTS> => "agents",
    }
}
