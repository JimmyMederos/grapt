use std::path::Path;

use grapt_api::wire::{
    ApplicationFuture, CompactRequestDto, CompactResponseDto, InstructionEntryKeyDto,
    InstructionEntryListDto, InstructionEntryPutDto, InstructionInspectionDto, InterruptRequestDto,
    MessageListQueryDto, MessageListView, NoContent, PromptRequestDto, PromptResponseDto,
    SandboxWorktreeConfigRequestDto, SandboxWorktreeConfigResponseDto,
    SessionActiveApplicationError, SessionActiveResponseDto, SessionAgentSelectDto,
    SessionCapabilityPutDto, SessionCompactApplicationError, SessionCreateApplicationError,
    SessionCreateRequestDto, SessionForkRequestDto, SessionListApplicationError,
    SessionListQueryDto, SessionLookupApplicationError, SessionMessageApplicationError,
    SessionMessageResponseDto, SessionMessagesApplicationError, SessionMessagesResponseDto,
    SessionModelSelectDto, SessionPendingListResponseDto, SessionPresetResponseDto,
    SessionPresetSelectDto, SessionPromptApplicationError, SessionRenameRequestDto,
    SessionResponseDto, SessionSubagentModelResponseDto, SessionsResponseDto,
    SideQuestionRequestDto, SideQuestionResponseDto, WireId,
};
use grapt_api::SealedPrincipal;
use grapt_types::{MessageId, SessionId, SessionLaunch};

use crate::application::read_projection::off_worker;
use crate::application::support::{active_read_failure, invalid};
use crate::application::{context, list, selection, session_title, ServerApplication};
use crate::history;
use crate::sandbox_worktree_config;
use crate::session_deletion;
use crate::writer_refusal::WriterRefusal;

pub(super) fn session_rename(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    request: SessionRenameRequestDto,
) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
    off_worker(
        application,
        move |application| session_title::manual(application, session_id.into_inner(), request),
        route_failed,
    )
}

pub(super) fn session_agent_select(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    request: SessionAgentSelectDto,
) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
    off_worker(
        application,
        move |application| selection::agent(application, session_id.into_inner(), request),
        route_failed,
    )
}

pub(super) fn session_model_select(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    request: SessionModelSelectDto,
) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
    let application = application.clone();
    Box::pin(async move {
        if let Ok(model) = serde_json::to_value(request.model().get()) {
            selection::await_composed(&application, &model).await;
        }
        off_worker(
            &application,
            move |application| selection::model(application, session_id.into_inner(), request),
            route_failed,
        )
        .await
    })
}

pub(super) fn session_preset_get(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
) -> ApplicationFuture<SessionPresetResponseDto, SessionLookupApplicationError> {
    selection::preset_get(application, session_id.into_inner())
}

pub(super) fn session_preset_select(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    request: SessionPresetSelectDto,
) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
    off_worker(
        application,
        move |application| selection::preset(application, session_id.into_inner(), request),
        route_failed,
    )
}

pub(super) fn session_subagent_model_get(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
) -> ApplicationFuture<SessionSubagentModelResponseDto, SessionLookupApplicationError> {
    selection::subagent_get(application, session_id.into_inner())
}

pub(super) fn session_subagent_model_set(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    request: Option<SessionModelSelectDto>,
) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
    let application = application.clone();
    Box::pin(async move {
        selection::subagent_set(&application, session_id.into_inner(), request).await
    })
}

pub(super) fn session_pending_list(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
) -> ApplicationFuture<SessionPendingListResponseDto, SessionLookupApplicationError> {
    application.read_projection(
        move |application| application.pending_list(session_id),
        |_| SessionLookupApplicationError::Unavailable,
    )
}

pub(super) fn session_capability_put(
    application: &ServerApplication,
    principal: SealedPrincipal,
    session_id: WireId<SessionId>,
    request: SessionCapabilityPutDto,
) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
    off_worker(
        application,
        move |application| {
            context::capability(application, principal, session_id.into_inner(), request)
        },
        route_failed,
    )
}

pub(super) fn instruction_entry_list(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
) -> ApplicationFuture<InstructionEntryListDto, SessionLookupApplicationError> {
    context::entries(application, session_id.into_inner())
}

pub(super) fn instruction_inspect(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
) -> ApplicationFuture<InstructionInspectionDto, SessionLookupApplicationError> {
    context::inspect(application, session_id.into_inner())
}

pub(super) fn instruction_entry_put(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    key: InstructionEntryKeyDto,
    request: InstructionEntryPutDto,
) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
    off_worker(
        application,
        move |application| context::put(application, session_id.into_inner(), key, request),
        route_failed,
    )
}

pub(super) fn instruction_entry_remove(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    key: InstructionEntryKeyDto,
) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
    off_worker(
        application,
        move |application| context::remove(application, session_id.into_inner(), key),
        route_failed,
    )
}

pub(super) fn session_list(
    application: &ServerApplication,
    query: SessionListQueryDto,
) -> ApplicationFuture<SessionsResponseDto, SessionListApplicationError> {
    application.read_projection(
        move |application| list::response(application, query),
        |_| SessionListApplicationError::Unavailable,
    )
}

pub(super) fn session_active(
    application: &ServerApplication,
    include_provider_waiting: bool,
) -> ApplicationFuture<SessionActiveResponseDto, SessionActiveApplicationError> {
    application.read_projection(
        // Both the projection's own refusal and the reader wait go through one
        // classifier, so a busy wait cannot become a bad request on either path.
        move |application| {
            application
                .active_session_response(include_provider_waiting)
                .map_err(|detail| active_read_failure(&detail.to_string()))
        },
        |detail| active_read_failure(&detail),
    )
}

/// Total budget for session creation (location discovery plus the advisory
/// Windows worktree-config preflight), strictly below the client's 30 s limit.
const SESSION_CREATE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(25);

pub(super) fn session_create(
    application: &ServerApplication,
    request: SessionCreateRequestDto,
    launch: Option<SessionLaunch>,
) -> ApplicationFuture<SessionResponseDto, SessionCreateApplicationError> {
    let application = application.clone();
    Box::pin(async move {
        let end = tokio::time::Instant::now() + SESSION_CREATE_DEADLINE;
        let bad = SessionCreateApplicationError::InvalidRequest;
        let requested_id = request.id().as_value().map(|id| id.as_inner().clone());
        let request = serde_json::to_value(request).map_err(|error| bad(invalid(error)))?;
        let prepared = application
            .prepare_create(&request, requested_id.clone(), launch)
            .await
            .map_err(bad)?;
        let creator = application.clone();
        let seed = prepared.seed;
        let created =
            tokio::task::spawn_blocking(move || creator.create_session(&seed, requested_id))
                .await
                .map_err(|error| bad(invalid(format!("session create task failed: {error}"))))?
                .map_err(create_refusal)?;
        let remaining = end
            .saturating_duration_since(tokio::time::Instant::now())
            .min(sandbox_worktree_config::CHECK_DEADLINE);
        observe_sandbox_worktree_config_within(
            &application,
            &created.record.session,
            Path::new(created.record.placement.directory()),
            remaining,
        )
        .await;
        created.response().map_err(bad)
    })
}

pub(super) fn session_get(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
) -> ApplicationFuture<SessionResponseDto, SessionLookupApplicationError> {
    application.read_session(session_id.into_inner())
}

async fn observe_sandbox_worktree_config(
    application: &ServerApplication,
    session: &SessionId,
    root: &Path,
) {
    observe_sandbox_worktree_config_within(
        application,
        session,
        root,
        sandbox_worktree_config::CHECK_DEADLINE,
    )
    .await;
}

async fn observe_sandbox_worktree_config_within(
    application: &ServerApplication,
    session: &SessionId,
    root: &Path,
    deadline: std::time::Duration,
) {
    let sandbox = application
        .executor
        .windows_sandbox_check(root, Path::new(&application.catalog_snapshot().directory));
    sandbox_worktree_config::observe_within(
        &application.sandbox_worktree_notices,
        session,
        root,
        sandbox,
        application.ensure_session_writer(session),
        deadline,
    )
    .await;
}

pub(super) fn session_sandbox_worktree_config_get(
    application: &ServerApplication,
    session: WireId<SessionId>,
) -> ApplicationFuture<SandboxWorktreeConfigResponseDto, SessionLookupApplicationError> {
    let application = application.clone();
    let session = session.into_inner();
    Box::pin(async move {
        let record = context::session_record(&application, &session)?;
        let root = Path::new(record.placement.directory());
        let sandbox = application
            .executor
            .windows_sandbox_check(root, Path::new(&application.catalog_snapshot().directory));
        let path = sandbox_worktree_config::inspect_with(root, sandbox)
            .await
            .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))?;
        observe_sandbox_worktree_config(&application, &session, root).await;
        let text = if path.is_some() {
            sandbox_worktree_config::WARNING
        } else {
            "No missing config.worktree warning for this session's current sandbox configuration."
        };
        sandbox_worktree_config::response(path, text)
    })
}

pub(super) fn session_sandbox_worktree_config_create(
    application: &ServerApplication,
    session: WireId<SessionId>,
    request: SandboxWorktreeConfigRequestDto,
) -> ApplicationFuture<SandboxWorktreeConfigResponseDto, SessionLookupApplicationError> {
    let application = application.clone();
    let session = session.into_inner();
    Box::pin(async move {
        let record = context::session_record(&application, &session)?;
        let root = Path::new(record.placement.directory());
        match application
            .executor
            .windows_sandbox_check(root, Path::new(&application.catalog_snapshot().directory))
        {
            sandbox_worktree_config::WindowsSandboxCheck::Enabled => {}
            sandbox_worktree_config::WindowsSandboxCheck::Disabled => {
                return Err(SessionLookupApplicationError::InvalidRequest(invalid(
                    "Windows sandbox is not enabled for this session",
                )));
            }
            sandbox_worktree_config::WindowsSandboxCheck::Unavailable(error) => {
                return Err(SessionLookupApplicationError::InvalidRequest(invalid(
                    error,
                )));
            }
        }
        sandbox_worktree_config::create_missing(root, request)
            .await
            .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))?;
        observe_sandbox_worktree_config(&application, &session, root).await;
        sandbox_worktree_config::response(
            None,
            "Created empty config.worktree outside the sandbox after explicit consent and re-checked it. The deny policy is unchanged.",
        )
    })
}

pub(super) fn session_delete(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    if_unmodified: bool,
) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
    off_worker(
        application,
        move |application| {
            session_deletion::delete_session(application, session_id.into_inner(), if_unmodified)
        },
        route_failed,
    )
}

pub(super) fn side_question(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    request: SideQuestionRequestDto,
) -> ApplicationFuture<SideQuestionResponseDto, SessionLookupApplicationError> {
    application.answer_side_question(session_id.into_inner(), request)
}

pub(super) fn session_fork(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    request: SessionForkRequestDto,
) -> ApplicationFuture<SessionResponseDto, SessionLookupApplicationError> {
    let application = application.clone();
    // The copy and its acknowledgment block on the writer: off the worker.
    Box::pin(async move {
        tokio::task::spawn_blocking(move || {
            application.fork_session_request(session_id.into_inner(), request)
        })
        .await
        .map_err(|error| {
            SessionLookupApplicationError::InvalidRequest(invalid(format!(
                "The fork task failed ({error}); list sessions before retrying."
            )))
        })?
    })
}

pub(super) fn session_messages_view(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    query: MessageListQueryDto,
    view: MessageListView,
) -> ApplicationFuture<SessionMessagesResponseDto, SessionMessagesApplicationError> {
    application.read_projection(
        move |application| {
            history::messages_get(application, &session_id.into_inner(), query, view)
        },
        |_| SessionMessagesApplicationError::Unavailable,
    )
}

pub(super) fn session_message(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    message_id: WireId<MessageId>,
) -> ApplicationFuture<SessionMessageResponseDto, SessionMessageApplicationError> {
    application.read_projection(
        move |application| {
            history::message_get(
                application,
                &session_id.into_inner(),
                &message_id.into_inner(),
            )
        },
        |_| SessionMessageApplicationError::Unavailable,
    )
}

pub(super) fn session_prompt(
    application: &ServerApplication,
    principal: SealedPrincipal,
    session_id: WireId<SessionId>,
    request: PromptRequestDto,
) -> ApplicationFuture<PromptResponseDto, SessionPromptApplicationError> {
    application.submit_prompt(principal, session_id, request)
}

pub(super) fn session_interrupt(
    application: &ServerApplication,
    principal: SealedPrincipal,
    session_id: WireId<SessionId>,
    request: InterruptRequestDto,
) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
    application.interrupt_with_pending(principal, session_id, request)
}

pub(super) fn session_compact(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    request: CompactRequestDto,
) -> ApplicationFuture<CompactResponseDto, SessionCompactApplicationError> {
    off_worker(
        application,
        move |application| application.submit_compact(session_id, request),
        |detail| SessionCompactApplicationError::InvalidRequest(invalid(detail)),
    )
}

/// A synchronous route whose blocking task failed never ran to an answer.
fn route_failed(detail: String) -> SessionLookupApplicationError {
    SessionLookupApplicationError::InvalidRequest(invalid(detail))
}

/// A busy writer is a retryable wait. A create whose writer job may have
/// committed says so; the rest keep the gateway's or the job's own reason.
fn create_refusal(refusal: WriterRefusal) -> SessionCreateApplicationError {
    match refusal {
        unavailable if unavailable.is_unavailable() => SessionCreateApplicationError::Unavailable,
        WriterRefusal::Gateway(error) if !error.nothing_committed() => {
            SessionCreateApplicationError::InvalidRequest(invalid(format!(
                "The create's outcome is unknown ({error}); list sessions before retrying."
            )))
        }
        other => SessionCreateApplicationError::InvalidRequest(invalid(other)),
    }
}
