use super::catalog::*;
use super::prelude::*;
use super::session::*;
use grapt_schema::{tri_state_ledger, Optional, OptionalNullable, Required};

closed_object! { pub struct CommandListResponseDto => "inline:command-list-response" {
    required data: BoundedVec<CommandInfoDto, MAX_CATALOG_ROWS> => "data",
    required location: LocationInfoDto => "location",
} }
closed_object! { pub struct SkillListResponseDto => "inline:skill-list-response" {
    required data: BoundedVec<SkillInfoDto, MAX_CATALOG_ROWS> => "data",
    optional warnings: BoundedVec<BoundedString<4096>, 512> => "warnings",
    required location: LocationInfoDto => "location",
} }
closed_object! { pub struct ReferenceListResponseDto => "inline:reference-list-response" {
    required data: BoundedVec<ReferenceInfoDto, MAX_CATALOG_ROWS> => "data",
    required location: LocationInfoDto => "location",
} }

string_enum! { pub enum PageOrderDto { Asc => "asc", Desc => "desc" } }
string_enum! { pub enum ParentFilterNullDto { Null => "null" } }
#[derive(Debug, Clone, PartialEq)]
pub enum ParentFilterDto {
    Session(WireId<grapt_types::SessionId>),
    Root(ParentFilterNullDto),
}

impl serde::Serialize for ParentFilterDto {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Session(session_id) => serde::Serialize::serialize(session_id, serializer),
            Self::Root(ParentFilterNullDto::Null) => serializer.serialize_str("null"),
        }
    }
}

impl<'de> serde::Deserialize<'de> for ParentFilterDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = <DtoString as serde::Deserialize>::deserialize(deserializer)?;
        if value.as_str() == "null" {
            return Ok(Self::Root(ParentFilterNullDto::Null));
        }
        WireId::parse(value.into_string())
            .map(Self::Session)
            .ok_or_else(|| <D::Error as serde::de::Error>::custom("invalid session identity"))
    }
}

closed_object! { pub struct ProjectCurrentLocationQueryValueDto => "operation:GET /api/project/current.query.location" {
    optional_nullable(grapt_schema::tri_state_ledger::WireProjectCurrentLocationDirectory) directory: DtoString => "directory",
    optional_nullable(grapt_schema::tri_state_ledger::WireProjectCurrentLocationWorkspace) workspace: WireId<grapt_types::WorkspaceId> => "workspace",
} }
closed_object! { pub struct ProjectCurrentLocationQueryDto => "operation:GET /api/project/current.query" {
    optional_nullable(grapt_schema::tri_state_ledger::WireProjectCurrentLocation) location: ProjectCurrentLocationQueryValueDto => "location",
    optional session: WireId<grapt_types::SessionId> => "session",
} }
closed_object! { pub struct ProviderLocationQueryValueDto => "operation:GET /api/provider.query.location" {
    optional_nullable(grapt_schema::tri_state_ledger::WireProviderLocationDirectory) directory: DtoString => "directory",
    optional_nullable(grapt_schema::tri_state_ledger::WireProviderLocationWorkspace) workspace: WireId<grapt_types::WorkspaceId> => "workspace",
} }
closed_object! { pub struct ProviderLocationQueryDto => "operation:GET /api/provider.query" {
    optional_nullable(grapt_schema::tri_state_ledger::WireProviderLocation) location: ProviderLocationQueryValueDto => "location",
    optional session: WireId<grapt_types::SessionId> => "session",
} }
closed_object! { pub struct ModelLocationQueryValueDto => "operation:GET /api/model.query.location" {
    optional_nullable(grapt_schema::tri_state_ledger::WireModelLocationDirectory) directory: DtoString => "directory",
    optional_nullable(grapt_schema::tri_state_ledger::WireModelLocationWorkspace) workspace: WireId<grapt_types::WorkspaceId> => "workspace",
} }
closed_object! { pub struct ModelLocationQueryDto => "operation:GET /api/model.query" {
    optional_nullable(grapt_schema::tri_state_ledger::WireModelLocation) location: ModelLocationQueryValueDto => "location",
    optional session: WireId<grapt_types::SessionId> => "session",
} }
closed_object! { pub struct ModelDefaultLocationQueryValueDto => "operation:GET /api/model/default.query.location" {
    optional_nullable(grapt_schema::tri_state_ledger::WireModelDefaultLocationDirectory) directory: DtoString => "directory",
    optional_nullable(grapt_schema::tri_state_ledger::WireModelDefaultLocationWorkspace) workspace: WireId<grapt_types::WorkspaceId> => "workspace",
} }
closed_object! { pub struct ModelDefaultLocationQueryDto => "operation:GET /api/model/default.query" {
    optional_nullable(grapt_schema::tri_state_ledger::WireModelDefaultLocation) location: ModelDefaultLocationQueryValueDto => "location",
    optional session: WireId<grapt_types::SessionId> => "session",
} }
closed_object! { pub struct AgentLocationQueryValueDto => "operation:GET /api/agent.query.location" {
    optional_nullable(grapt_schema::tri_state_ledger::WireAgentLocationDirectory) directory: DtoString => "directory",
    optional_nullable(grapt_schema::tri_state_ledger::WireAgentLocationWorkspace) workspace: WireId<grapt_types::WorkspaceId> => "workspace",
} }
closed_object! { pub struct AgentLocationQueryDto => "operation:GET /api/agent.query" {
    optional_nullable(grapt_schema::tri_state_ledger::WireAgentLocation) location: AgentLocationQueryValueDto => "location",
    optional session: WireId<grapt_types::SessionId> => "session",
} }
closed_object! { named pub struct SessionListQueryDto => "inline:session-list-query" {
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionListWorkspace) workspace: WorkspaceIdDto => "workspace",
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionListLimit) limit: DtoString => "limit",
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionListOrder) order: PageOrderDto => "order",
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionListSearch) search: BoundedString<1024> => "search",
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionListParentId) parent_id: ParentFilterDto => "parentID",
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionListDirectory) directory: DtoString => "directory",
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionListProject) project: WireId<grapt_types::ProjectId> => "project",
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionListSubpath) subpath: DtoString => "subpath",
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionListCursor) cursor: DtoString => "cursor",
} }
closed_object! { pub struct MessageListQueryDto => "inline:message-list-query" {
    optional_nullable(grapt_schema::tri_state_ledger::WireMessageListLimit) limit: DtoString => "limit",
    optional_nullable(grapt_schema::tri_state_ledger::WireMessageListOrder) order: PageOrderDto => "order",
    optional_nullable(grapt_schema::tri_state_ledger::WireMessageListCursor) cursor: DtoString => "cursor",
} }
closed_object! { pub struct SessionRenameRequestDto => "inline:session-rename" {
    required title: DtoString => "title",
}}

closed_object! { pub struct SessionAgentSelectDto => "inline:session-agent-select" {
    required agent: WireId<grapt_types::AgentId> => "agent",
}}

string_enum! { pub enum PermissionPresetDto {
    Inspect => "inspect", Author => "author", Maintainer => "maintainer", Bypass => "bypass"
} }
closed_object! { pub struct SessionPresetDataDto => "inline:session-preset-data" {
    nullable selected: PermissionPresetDto => "selected",
    required effective: PermissionPresetDto => "effective",
}}
closed_object! { pub struct SessionPresetResponseDto => "inline:session-preset-response" {
    required data: SessionPresetDataDto => "data",
}}

/// The Session has admitted work and its execution mode cannot change yet.
pub const SESSION_MODE_BUSY_KIND: &str = "session-mode-busy";

/// The service cannot reserve custody to change the Session mode.
pub const SESSION_MODE_CAPACITY_KIND: &str = "session-mode-capacity";

closed_object! { pub struct SessionPresetSelectDto => "inline:session-preset-select" {
    required preset: DtoString => "preset",
}}

closed_object! { pub struct SandboxWorktreeConfigRequestDto => "inline:sandbox-worktree-config-request" {
    required consent: bool => "consent",
    required path: DtoString => "path",
} }
closed_object! { pub struct SandboxWorktreeConfigDataDto => "inline:sandbox-worktree-config-data" {
    required missing: bool => "missing",
    optional path: DtoString => "path",
    required text: DtoString => "text",
} }
closed_object! { pub struct SandboxWorktreeConfigResponseDto => "inline:sandbox-worktree-config-response" {
    required data: SandboxWorktreeConfigDataDto => "data",
} }

closed_object! { pub struct InputUserMessageDto => "inline:input-user-message" {
    required kind: SessionPendingUserDtoType => "type",
    required data: SessionPendingUserDataDto => "data",
    required delivery: SessionPendingUserDtoDelivery => "delivery",
}}

closed_object! { pub struct InputSyntheticMessageDto => "inline:input-synthetic-message" {
    required kind: SessionPendingSyntheticDtoType => "type",
    required data: SessionPendingSyntheticDataDto => "data",
    required delivery: SessionPendingUserDtoDelivery => "delivery",
}}

tagged_union! {
    pub enum InputAdmittedMessageDto => "inline:input-admitted-message", tag "type" {
        User(InputUserMessageDto) => "user",
        Synthetic(InputSyntheticMessageDto) => "synthetic",
    }
}

closed_object! { pub struct InputAdmittedData => "inline:input-admitted-data" {
    required session_id: WireId<grapt_types::SessionId> => "sessionID",
    required input_id: WireId<grapt_types::MessageId> => "inputID",
    required input: InputAdmittedMessageDto => "input",
}}

closed_object! { pub struct InputPromotedData => "inline:input-promoted-data" {
    required session_id: WireId<grapt_types::SessionId> => "sessionID",
    required input_id: WireId<grapt_types::MessageId> => "inputID",
}}

/// The longest a Session create or model select that names a model not yet
/// composed waits for a provider refresh already on its way, such as model
/// discovery right after start, before it answers.
pub const SESSION_MODEL_REFRESH_WAIT: std::time::Duration = std::time::Duration::from_secs(45);
/// How long a client waits for a Session create or model select: the
/// service's whole refresh wait, then time to commit and answer.
pub const SESSION_MODEL_SELECT_ALLOWANCE: std::time::Duration = std::time::Duration::from_secs(60);

closed_object! { pub struct SessionModelSelectDto => "inline:session-model-select" {
    required model: ModelRefDto => "model",
}}

closed_object! { pub struct SessionSubagentModelResponseDto => "inline:session-subagent-model-response" {
    nullable data: ModelRefDto => "data",
}}

closed_object! { pub struct SessionCreateRequestDto => "inline:session-create-request" {
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionCreateId) id: WireId<grapt_types::SessionId> => "id",
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionCreateAgent) agent: WireId<grapt_types::AgentId> => "agent",
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionCreateModel) model: ModelRefDto => "model",
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionCreateLocation) location: LocationRefDto => "location",
} }
closed_object! { named pub struct PromptRequestDto => "inline:prompt-request" {
    optional_nullable(grapt_schema::tri_state_ledger::WirePromptId) id: WireId<grapt_types::MessageId> => "id",
    required text: PromptText => "text",
    optional files: BoundedVec<PromptInputFileAttachmentDto, MAX_PROMPT_FILES> => "files",
    optional agents: BoundedVec<PromptAgentAttachmentDto, MAX_PROMPT_AGENTS> => "agents",
    optional metadata: OpenObject => "metadata",
    optional max_budget_usd: FiniteF64 => "maxBudgetUsd",
    optional_nullable(grapt_schema::tri_state_ledger::WirePromptDelivery) delivery: SessionPendingUserDtoDelivery => "delivery",
    optional_nullable(grapt_schema::tri_state_ledger::WirePromptResume) resume: bool => "resume",
} }

impl PromptRequestDto {
    pub fn new(
        id: OptionalNullable<WireId<grapt_types::MessageId>, tri_state_ledger::WirePromptId>,
        text: Required<PromptText>,
        files: Optional<BoundedVec<PromptInputFileAttachmentDto, MAX_PROMPT_FILES>>,
        agents: Optional<BoundedVec<PromptAgentAttachmentDto, MAX_PROMPT_AGENTS>>,
        metadata: Optional<OpenObject>,
        delivery: OptionalNullable<
            SessionPendingUserDtoDelivery,
            tri_state_ledger::WirePromptDelivery,
        >,
        resume: OptionalNullable<bool, tri_state_ledger::WirePromptResume>,
    ) -> Self {
        Self {
            id,
            text,
            files,
            agents,
            metadata,
            max_budget_usd: Optional::absent(),
            delivery,
            resume,
        }
    }
}
closed_object! { pub struct InterruptRequestDto => "inline:interrupt-request" {
    optional_nullable(grapt_schema::tri_state_ledger::WireInterruptExecutionId) execution_id: WireId<grapt_types::ExecutionId> => "executionID",
    optional resume_pending: bool => "resumePending",
    optional stop_processes: bool => "stopProcesses",
    optional input_id: WireId<grapt_types::MessageId> => "inputID",
} }

closed_object! { pub struct ProviderListResponseDto => "inline:provider-list-response" {
    required location: LocationInfoDto => "location",
    required data: BoundedVec<ProviderInfoDto, MAX_CATALOG_ROWS> => "data",
} }
closed_object! { pub struct ModelListResponseDto => "inline:model-list-response" {
    required location: LocationInfoDto => "location",
    required data: BoundedVec<ModelInfoDto, MAX_MODEL_ROWS> => "data",
} }
closed_object! { pub struct ModelDefaultResponseDto => "inline:model-default-response" {
    required location: LocationInfoDto => "location",
    nullable data: ModelInfoDto => "data",
} }
closed_object! { pub struct AgentListResponseDto => "inline:agent-list-response" {
    required location: LocationInfoDto => "location",
    required data: BoundedVec<AgentInfoDto, MAX_CATALOG_ROWS> => "data",
} }
closed_object! { pub struct SessionActiveResponseDto => "inline:session-active-response" {
    required data: BoundedMap<WireId<grapt_types::SessionId>, SessionActiveDto, MAX_SESSION_ROWS> => "data",
} }
closed_object! { pub struct SessionResponseDto => "inline:session-response" {
    required data: SessionInfoDto => "data",
} }
closed_object! { pub struct PromptResponseDto => "inline:prompt-response" {
    required data: SessionPendingUserDto => "data",
    optional queued: PromptQueuedDto => "queued",
} }

// Present when the prompt was admitted but its turn was blocked before it
// began: the prompt stays queued for the Session's next turn, and this says
// why, even if the durable not-run-yet notice could not be written.
closed_object! { pub struct PromptQueuedDto => "inline:prompt-queued" {
    required reason: DtoString => "reason",
} }

named_newtype! { pub struct ProjectListResponseDto(BoundedVec<ProjectDto, MAX_CATALOG_ROWS>) => "inline:project-list-response" }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoContent;

impl NoContent {
    pub const fn encoded(self) -> &'static [u8] {
        &[]
    }
}

closed_object! { pub struct SessionSubagentModelSelectedData => "inline:session-subagent-model-selected" {
    required session_id: WireId<grapt_types::SessionId> => "sessionID",
    required model: ModelRefDto => "model",
}}
closed_object! { pub struct SessionModelSelectedData => "inline:session-model-selected" {
    required session_id: WireId<grapt_types::SessionId> => "sessionID",
    required model: ModelRefDto => "model",
}}
closed_object! { pub struct SessionAgentSelectedData => "inline:session-agent-selected" {
    required session_id: WireId<grapt_types::SessionId> => "sessionID",
    required agent: WireId<grapt_types::AgentId> => "agent",
}}
closed_object! { pub struct SessionSubagentModelClearedData => "inline:session-subagent-model-cleared" {
    required session_id: WireId<grapt_types::SessionId> => "sessionID",
}}

// Native conversation editing; these routes do not restore filesystem effects.
closed_object! { pub struct SessionRewindPreviewRequestDto => "inline:session-rewind-preview-request" {
    required prompts: PositiveU64 => "prompts",
} }
closed_object! { pub struct SessionRewindRequestDto => "inline:session-rewind-request" {
    required message_id: WireId<grapt_types::MessageId> => "messageID",
    required tip: NonNegativeU64 => "tip",
} }
closed_object! { pub struct SessionRewindSelectionDto => "inline:session-rewind-selection" {
    required session_id: WireId<grapt_types::SessionId> => "sessionID",
    required message_id: WireId<grapt_types::MessageId> => "messageID",
    required tip: NonNegativeU64 => "tip",
    required prompt: PromptText => "prompt",
} }
closed_object! { pub struct SessionRewindPreviewResponseDto => "inline:session-rewind-preview-response" {
    required data: SessionRewindSelectionDto => "data",
} }
closed_object! { pub struct SessionRewindCommittedDto => "inline:session-rewind-committed" {
    required session_id: WireId<grapt_types::SessionId> => "sessionID",
    required message_id: WireId<grapt_types::MessageId> => "messageID",
    required committed_seq: NonNegativeU64 => "committedSeq",
    required prompt: PromptText => "prompt",
} }
closed_object! { pub struct SessionRewindResponseDto => "inline:session-rewind-response" {
    required data: SessionRewindCommittedDto => "data",
} }

string_enum! { pub enum SessionUndoStatusDto { Applied => "applied", Refused => "refused", Quarantined => "quarantined" } }

// File undo is an explicit native command, separate from conversation rewind.
closed_object! { pub struct SessionUndoPreviewRequestDto => "inline:session-undo-preview-request" { } }
closed_object! { pub struct SessionUndoRequestDto => "inline:session-undo-request" {
    required input_id: WireId<grapt_types::MessageId> => "inputID",
    required target: DtoString => "target",
} }
closed_object! { named pub struct SessionUndoSelectionDto => "inline:session-undo-selection" {
    required session_id: WireId<grapt_types::SessionId> => "sessionID",
    required input_id: WireId<grapt_types::MessageId> => "inputID",
    required target: DtoString => "target",
    required paths: BoundedVec<DtoString, 32> => "paths",
    required incomplete_patches: NonNegativeU64 => "incompletePatches",
    required writes: NonNegativeU64 => "writes",
    required deletes: NonNegativeU64 => "deletes",
    required bytes: NonNegativeU64 => "bytes",
    optional note: DtoString => "note",
} }
closed_object! { pub struct SessionUndoPreviewResponseDto => "inline:session-undo-preview-response" {
    required data: SessionUndoSelectionDto => "data",
} }
closed_object! { pub struct SessionUndoCommittedDto => "inline:session-undo-committed" {
    required status: SessionUndoStatusDto => "status",
    required message: DtoString => "message",
    required session_id: WireId<grapt_types::SessionId> => "sessionID",
    required input_id: WireId<grapt_types::MessageId> => "inputID",
    required target: DtoString => "target",
} }
closed_object! { pub struct SessionUndoResponseDto => "inline:session-undo-response" {
    required data: SessionUndoCommittedDto => "data",
} }

// One user-typed shell command run in the Session's working directory. The
// optional `id` names the event the run is recorded under.
closed_object! { pub struct SessionShellRequestDto => "inline:session-shell-request" {
    optional_nullable(grapt_schema::tri_state_ledger::WireSessionShellId) id: WireId<grapt_types::EventId> => "id",
    required command: DtoString => "command",
} }

// Settles nested tool starts that process loss left without a result: each is
// recorded as an unknown effect so the Session can continue, warned.
closed_object! { pub struct SessionReconcileRequestDto => "inline:session-reconcile-request" { } }
closed_object! { pub struct SessionReconciledDto => "inline:session-reconciled" {
    required session_id: WireId<grapt_types::SessionId> => "sessionID",
    required reconciled: NonNegativeU64 => "reconciled",
} }
closed_object! { pub struct SessionReconcileResponseDto => "inline:session-reconcile-response" {
    required data: SessionReconciledDto => "data",
} }

pub const MAX_WORKSPACE_DIFF_BYTES: usize = 128 * 1024;

closed_object! { pub struct WorkspaceDiffDataDto => "inline:workspace-diff-data" {
    required is_git: bool => "isGit",
    required text: BoundedString<MAX_WORKSPACE_DIFF_BYTES> => "text",
} }
closed_object! { pub struct WorkspaceDiffResponseDto => "inline:workspace-diff-response" {
    required location: LocationInfoDto => "location",
    required data: WorkspaceDiffDataDto => "data",
} }

/// Ordinary requests retain the 64 KiB host limit; text keeps its own bound.
pub fn decode_image_prompt(bytes: &[u8]) -> Result<PromptRequestDto, super::codec::DtoCodecError> {
    use super::limits::{MAX_LARGE_REQUEST_BODY_BYTES, MAX_NESTED_ITEMS};
    let limits = grapt_schema::DecodeLimits::new(MAX_LARGE_REQUEST_BODY_BYTES, MAX_NESTED_ITEMS)
        .map_err(|_| super::codec::DtoCodecError::Limits)?;
    let dto: PromptRequestDto = grapt_schema::decode_json(bytes, limits)?;
    if bytes.len() > super::limits::MAX_REQUEST_DTO_BYTES {
        let has_images = dto.files().as_present().is_some_and(|files| {
            files
                .as_slice()
                .iter()
                .any(|file| file.uri().get().as_str().starts_with("data:image/"))
        });
        if !has_images {
            return Err(super::codec::DtoCodecError::PageBytes);
        }
    }
    Ok(dto)
}
