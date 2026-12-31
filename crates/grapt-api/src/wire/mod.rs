//! Handwritten bounded Dogfood-0 API contract.

pub(crate) use response::{host_stopped_response, unauthorized_response};

/// Whether a request opens one of the event streams, which hold a stream
/// permit instead of an ordinary request slot.
pub(crate) fn is_event_stream(method: &axum::http::Method, path: &str) -> bool {
    *method == axum::http::Method::GET && matches!(path, DOGFOOD_EVENT_PATH | CAPTURE_EVENT_PATH)
}

mod application;
mod capture;
mod capture_wire;
#[path = "vocabulary/catalog.rs"]
mod catalog;
pub mod codec;
mod outcome;
pub use codec::{FormObject, ToolInputObject};
#[path = "vocabulary/connections.rs"]
mod connections;
mod integration_auth;
pub use integration_auth::*;
mod integration_routes;
pub use integration_routes::{
    register_integration_routes, IntegrationApplicationPort, INTEGRATION_ROUTE_COUNT,
};
mod pending_application;
pub use pending_application::{
    register_pending_capture_event_route, register_pending_dogfood_routes, ApplicationSlot,
};
mod claude_plugin;
pub use claude_plugin::{
    register_claude_plugin_route, ClaudePluginApplicationPort, ClaudePluginRequestDto,
    ClaudePluginResponseDto, CLAUDE_PLUGIN_ALLOWANCE,
};
mod hook_import {
    //! Explicit operator migration; hook command text never enters diagnostics.
    use super::{BoundedString, BoundedVec};
    use serde::{Deserialize, Serialize};

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct HookImportRequestDto {
        pub hooks: BoundedString<65536>,
        pub apply: bool,
    }
    impl std::fmt::Debug for HookImportRequestDto {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter
                .debug_struct("HookImportRequestDto")
                .field("apply", &self.apply)
                .finish_non_exhaustive()
        }
    }

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct HookImportResponseDto {
        pub imported: BoundedVec<BoundedString<128>, 32>,
        pub skipped: BoundedVec<BoundedString<128>, 32>,
    }
}
pub use hook_import::{HookImportRequestDto, HookImportResponseDto};
mod host_control;
pub use host_control::{
    HostControlApplicationPort, HostControlRequest, HostControlResponse, HostInputAcceptanceDto,
    HostInputKindDto, HostInputReadbackDto, HostNoticeBindingDto, HostNoticeBindingStatusDto,
    HostServiceIdentityDto, NativeMailResumeRequestDto, NativeNoticeRequestDto,
};
mod mcp_configuration {
    //! Explicit operator edits to the user-owned MCP configuration.
    use super::{BoundedString, OpenObject};
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
    pub enum McpConfigurationRequestDto {
        Add { config: OpenObject },
        Remove {},
        SetEnabled { enabled: bool },
        ApproveProject { fingerprint: BoundedString<64> },
        RevokeProjectApproval {},
    }
}
pub use mcp_configuration::McpConfigurationRequestDto;
mod session_snapshot;
pub use session_snapshot::{
    SessionSnapshotApplicationPort, SessionSnapshotExecutionDto, SessionSnapshotProvisionalDto,
    SessionSnapshotProvisionalKindDto, SessionSnapshotResponseDto, SessionSnapshotRevisionDto,
    MAX_PROVISIONAL_BLOCKS,
};
mod mcp_approval;
pub use mcp_approval::McpApprovalPreviewDto;
mod mcp_content;
pub use mcp_content::{McpContentRequestDto, McpContentResponseDto, McpUserContentDto};
mod mcp_auth;
pub use mcp_auth::{McpAuthRequestDto, McpAuthResponseDto, McpAuthState};
pub mod dto;
mod events;
mod tool_progress;
mod utf16_text;
mod workspace_worktree;
pub use tool_progress::{
    ToolCalledData, ToolCalledError, ToolFailedData, ToolInputStartedData, ToolProgressData,
    ToolProgressEntry, ToolProgressMetadata, ToolProgressStatus, ToolResultProjection,
    ToolSuccessData,
};
pub use workspace_worktree::{
    WorkspaceWorktreeDataDto, WorkspaceWorktreeEffectDto, WorkspaceWorktreeRequestDto,
    WorkspaceWorktreeResponseDto,
};
#[path = "vocabulary/form.rs"]
mod form;
pub mod limits;
#[path = "vocabulary/operations.rs"]
mod operations;
#[path = "vocabulary/permission.rs"]
mod permission;
#[path = "vocabulary/permission_preview.rs"]
mod permission_preview;
pub use crate::window_lease::{
    CloseRegistry, WindowClaim, WindowId, WindowWatch, DEFAULT_CLOSE_GRACE, MAX_RETAINED_SESSIONS,
    STALL_TICK,
};
mod query;
mod request_body;
mod response;
mod routes;
#[path = "vocabulary/shell.rs"]
mod shell;
mod sse;
#[path = "vocabulary/usage.rs"]
mod usage;
mod prelude {
    pub(crate) use std::fmt;

    pub(crate) use crate::wire::dto::{
        bounded_id, closed_object, encoding_receipt, field_type, finish_field, named_newtype,
        presence_row, serialize_field, serialized_field_count, string_enum, tagged_union,
        Base64Dto, BoundedMap, BoundedString, BoundedVec, DtoString, FiniteF64,
        FiniteOrSentinelF64, NamedSchema, NonNegativeU64, OpenObject, PositiveU64, PromptText,
        SafeTokenCount, TrueValue, WireI64, WireId, MAX_CATALOG_ROWS, MAX_MESSAGE_ROWS,
        MAX_METADATA_KEYS, MAX_MODEL_ROWS, MAX_NESTED_ITEMS, MAX_PROMPT_AGENTS, MAX_PROMPT_FILES,
        MAX_SESSION_ROWS,
    };
}
#[path = "vocabulary/session.rs"]
mod session;
#[path = "vocabulary/session_state.rs"]
mod session_state;
pub use session_state::*;
#[path = "vocabulary/session_context.rs"]
mod session_context;
pub use session_context::*;

pub use application::{
    ActiveFields, ApplicationPort, ApplicationRequest, CatalogRequest, FormRequest,
    InstructionRequest, McpRequest, PermissionRequest, SessionConfigRequest,
    SessionEditApplicationPort, SessionEditRequest, SessionRequest, SessionTurnRequest,
    WorkspaceRequest,
};
pub use capture::CaptureApplicationPort;
pub use capture::{
    register_capture_event_route, CapturePage, CapturePageError, CapturePageRow,
    CAPTURE_PROTOCOL_VERSION,
};
pub use capture_wire::{CaptureStreamTerminal, CAPTURE_EVENT_PATH};
pub use catalog::*;
pub use codec::{
    decode_page, decode_request, encode_page, Base64Dto, BoundedMap, BoundedString, BoundedVec,
    DtoCodecError, DtoString, FiniteF64, FiniteOrSentinelF64, OpenObject, OpenValueView,
    PromptText, SafeTokenCount, WireId,
};
pub use connections::*;
pub use dto::{
    NamedSchema, TriStateEncodingReceipt, MAX_CATALOG_ROWS, MAX_MODEL_ROWS, WIRE_DTO_VERSION,
};
pub use events::{
    AggregateIdDto, CompactionEndedData, CompactionReason, ContinuityAttentionData,
    ContinuityAttentionInfo, ContinuityDegradedReason, DogfoodEvent, DurableEvent, DurableEventRef,
    ExecutionFailedData, ExecutionInterruptedData, ExecutionSucceededData, InterruptReason,
    LiveEvent, MailAttentionData, MailAttentionInfo, MailPendingCount, McpCatalogChangedData,
    ProvidersChangedData, ServerConnectedData, ServerConnectedEvent, ServerStoppingData,
    SessionProgressData, SessionStatusAction, SessionStatusData, SessionStatusInfo,
    SessionStatusPhase, SessionTitleChangedData, SkillsChangedData, SliceDeltaData, SliceEndedData,
    SliceStartedData, StepStartedData, UsageUpdatedData, WebSearchUpdatedData,
};
pub use form::*;
pub use limits::{WireLimitValues, WireLimits, WireLimitsError, WIRE_PRODUCTION_LIMITS};
pub use operations::*;
pub use outcome::{
    ApplicationFuture, ApplicationUnavailable, ApplicationUnavailableError,
    CatalogApplicationError, FormCancelApplicationError, FormCreateApplicationError,
    FormLookupApplicationError, FormReplyApplicationError, PermissionApplicationError,
    SessionActiveApplicationError, SessionCompactApplicationError, SessionCreateApplicationError,
    SessionListApplicationError, SessionLookupApplicationError, SessionMessageApplicationError,
    SessionMessagesApplicationError, SessionPromptApplicationError,
    SessionReconcileApplicationError, SessionRewindApplicationError, SessionShellApplicationError,
    SessionUndoApplicationError,
};
pub use query::MessageListView;
pub use shell::*;
pub use usage::*;
pub use utf16_text::{Utf16Text, Utf16TextPublic};
/// The frozen permission list consumes the same closed `LocationQuery` shape
/// as the other location-scoped catalog endpoints. The alias deliberately
/// shares that generic wire shape while the application request keeps a
/// permission-specific type name, so the query cannot disappear into a
/// query-less dispatch variant again.
pub type PermissionLocationQueryDto = ProjectCurrentLocationQueryDto;
pub use permission::*;
pub use permission_preview::*;
pub use query::{UsageDaysQuery, MAX_QUERY_BYTES, MAX_QUERY_PAIRS};
pub use routes::{
    register_ephemeral_dogfood_routes, DogfoodRouteRegistrationError, DOGFOOD_NON_SSE_ROUTE_COUNT,
};
pub use session::*;
pub use sse::{
    register_dogfood_event_route, ApprovalWatch, DogfoodEventHub, DogfoodEventSubscription,
    ProvisionalBlock, ProvisionalChange, ProvisionalKind, ProvisionalText, PublishReceipt,
    ReconcileCounts, ReconcileReason, ReplayCounts, SseError, SseLimitValues, SseLimits,
    StatusHydrator, StreamEnd, StreamEndCause, StreamEndObserver, DOGFOOD_EVENT_PATH,
    MAX_POSITIONED_FRAME_BYTES, MAX_SSE_EVENT_BYTES, MAX_SSE_FRAME_BYTES, MAX_SSE_PENDING_EVENTS,
    MAX_SSE_SUBSCRIBERS,
};
