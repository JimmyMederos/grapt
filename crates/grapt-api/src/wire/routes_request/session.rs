//! Request decoding for session configuration, forms, turns, and permission endpoints.

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;

use crate::wire::application::ApplicationRequest;
use crate::wire::query::{self, QueryError};
use crate::wire::request_body::{body, fork_body, image_prompt_body};
use crate::wire::{
    self as wire, CompactRequestDto, InterruptRequestDto, PermissionCreateRequestDto,
    PermissionReplyRequestDto, SessionCreateRequestDto,
};

use super::{
    form_id, launch_header, location_headers, message_id, no_query, permission_id,
    query_error_response, session_id, session_only, FormTargetEndpoint, PermissionEndpoint,
    SessionConfigBodyEndpoint, SessionConfigEndpoint, SessionFormEndpoint, SessionTurnBodyEndpoint,
    SessionTurnEndpoint,
};

pub(super) async fn decode_session_config(
    endpoint: SessionConfigEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    match endpoint {
        SessionConfigEndpoint::List => query::session_list(raw_query)
            .map(ApplicationRequest::SessionList)
            .map_err(query_error_response),
        SessionConfigEndpoint::Active => no_query(raw_query)
            .map(|()| ApplicationRequest::SessionActive)
            .map_err(query_error_response),
        SessionConfigEndpoint::Create => {
            // Read the launch header BEFORE the body consumes the request, and
            // refuse an unreadable one rather than defaulting it to a windowed
            // launch: a stated headless mode silently read as interactive would
            // arm the close grace against a Session that was meant to run alone.
            match no_query(raw_query).and_then(|()| launch_header::launch(request.headers())) {
                Ok(launch) => body::<SessionCreateRequestDto>(request)
                    .await
                    .map(|request| ApplicationRequest::SessionCreate { request, launch }),
                Err(error) => Err(query_error_response(error)),
            }
        }
        SessionConfigEndpoint::PresetGet => session_only(&request)
            .map(ApplicationRequest::SessionPresetGet)
            .map_err(query_error_response),
        SessionConfigEndpoint::SandboxWorktreeConfigGet => session_only(&request)
            .map(ApplicationRequest::SessionSandboxWorktreeConfigGet)
            .map_err(query_error_response),
        SessionConfigEndpoint::SubagentModelGet => session_only(&request)
            .map(ApplicationRequest::SessionSubagentModelGet)
            .map_err(query_error_response),
        SessionConfigEndpoint::SubagentModelClear => session_only(&request)
            .map(ApplicationRequest::SessionSubagentModelClear)
            .map_err(query_error_response),
        SessionConfigEndpoint::Get => session_only(&request)
            .map(ApplicationRequest::SessionGet)
            .map_err(query_error_response),
        SessionConfigEndpoint::Delete => session_only(&request)
            .map(ApplicationRequest::SessionDelete)
            .map_err(query_error_response),
    }
}

pub(super) async fn decode_session_config_body(
    endpoint: SessionConfigBodyEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session_id = session_only(&request).map_err(query_error_response)?;
    match endpoint {
        SessionConfigBodyEndpoint::SessionRename => Ok(ApplicationRequest::SessionRename {
            session_id,
            request: body::<wire::SessionRenameRequestDto>(request).await?,
        }),
        SessionConfigBodyEndpoint::SessionAgentSelect => {
            Ok(ApplicationRequest::SessionAgentSelect {
                session_id,
                request: body::<wire::SessionAgentSelectDto>(request).await?,
            })
        }
        SessionConfigBodyEndpoint::SessionModelSelect => {
            Ok(ApplicationRequest::SessionModelSelect {
                session_id,
                request: body::<wire::SessionModelSelectDto>(request).await?,
            })
        }
        SessionConfigBodyEndpoint::SessionPresetSelect => {
            Ok(ApplicationRequest::SessionPresetSelect {
                session_id,
                request: body::<wire::SessionPresetSelectDto>(request).await?,
            })
        }
        SessionConfigBodyEndpoint::SessionSandboxWorktreeConfigCreate => {
            Ok(ApplicationRequest::SessionSandboxWorktreeConfigCreate {
                session_id,
                request: body::<wire::SandboxWorktreeConfigRequestDto>(request).await?,
            })
        }
        SessionConfigBodyEndpoint::SessionSubagentModelSet => {
            Ok(ApplicationRequest::SessionSubagentModelSet {
                session_id,
                request: body::<wire::SessionModelSelectDto>(request).await?,
            })
        }
        SessionConfigBodyEndpoint::SideQuestion => Ok(ApplicationRequest::SideQuestion {
            session_id,
            request: body::<wire::SideQuestionRequestDto>(request).await?,
        }),
        SessionConfigBodyEndpoint::SessionFork => Ok(ApplicationRequest::SessionFork {
            session_id,
            request: fork_body(request).await?,
        }),
    }
}

pub(super) async fn decode_session_forms(
    endpoint: SessionFormEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    match endpoint {
        SessionFormEndpoint::FormList => session_only(&request)
            .map(ApplicationRequest::SessionFormList)
            .map_err(query_error_response),
        SessionFormEndpoint::PendingList => session_only(&request)
            .map(ApplicationRequest::SessionPendingList)
            .map_err(query_error_response),
        SessionFormEndpoint::FormCreate => {
            let session_id = session_only(&request).map_err(query_error_response)?;
            let request = body::<wire::FormCreateRequestDto>(request).await?;
            Ok(ApplicationRequest::SessionFormCreate {
                session_id,
                request,
            })
        }
    }
}

pub(super) async fn decode_form_target(
    endpoint: FormTargetEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    let is_global = request
        .uri()
        .path()
        .starts_with("/api/session/global/form/");
    if is_global {
        let query = location_headers::global_form(raw_query, request.headers())
            .map_err(query_error_response)?;
        let form_id = form_id(request.uri().path()).map_err(query_error_response)?;
        return match endpoint {
            FormTargetEndpoint::Get => Ok(ApplicationRequest::GlobalFormGet { form_id, query }),
            FormTargetEndpoint::State => Ok(ApplicationRequest::GlobalFormState { form_id, query }),
            FormTargetEndpoint::Reply => Ok(ApplicationRequest::GlobalFormReply {
                form_id,
                query,
                request: body::<wire::FormReplyRequestDto>(request).await?,
            }),
            // Cancel carries no payload in the frozen contract, so it must not
            // read a body: requiring one would refuse the only call a client makes.
            FormTargetEndpoint::Cancel => {
                Ok(ApplicationRequest::GlobalFormCancel { form_id, query })
            }
        };
    }
    let session_id = session_only(&request).map_err(query_error_response)?;
    let form_id = form_id(request.uri().path()).map_err(query_error_response)?;
    match endpoint {
        FormTargetEndpoint::Get => Ok(ApplicationRequest::SessionFormGet {
            session_id,
            form_id,
        }),
        FormTargetEndpoint::State => Ok(ApplicationRequest::SessionFormState {
            session_id,
            form_id,
        }),
        FormTargetEndpoint::Reply => Ok(ApplicationRequest::SessionFormReply {
            session_id,
            form_id,
            request: body::<wire::FormReplyRequestDto>(request).await?,
        }),
        FormTargetEndpoint::Cancel => Ok(ApplicationRequest::SessionFormCancel {
            session_id,
            form_id,
        }),
    }
}

pub(super) fn decode_session_turns(
    endpoint: SessionTurnEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, QueryError> {
    match endpoint {
        SessionTurnEndpoint::Messages => (|| {
            let session_id = session_id(request.uri().path())?;
            let (query, view) = query::message_list(request.uri().query())?;
            Ok(ApplicationRequest::SessionMessages {
                session_id,
                query,
                view,
            })
        })(),
        SessionTurnEndpoint::Message => (|| {
            let session_id = session_only(&request)?;
            let message_id = message_id(request.uri().path())?;
            Ok(ApplicationRequest::SessionMessage {
                session_id,
                message_id,
            })
        })(),
        SessionTurnEndpoint::Snapshot => session_only(&request)
            .map(|session_id| ApplicationRequest::SessionSnapshot { session_id }),
    }
}

pub(super) async fn decode_session_turn_body(
    endpoint: SessionTurnBodyEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session_id = session_only(&request).map_err(query_error_response)?;
    match endpoint {
        SessionTurnBodyEndpoint::Prompt => Ok(ApplicationRequest::SessionPrompt {
            session_id,
            request: image_prompt_body(request).await?,
        }),
        SessionTurnBodyEndpoint::Interrupt => Ok(ApplicationRequest::SessionInterrupt {
            session_id,
            request: body::<InterruptRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::RewindPreview => Ok(ApplicationRequest::SessionRewindPreview {
            session_id,
            request: body::<wire::SessionRewindPreviewRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::Rewind => Ok(ApplicationRequest::SessionRewind {
            session_id,
            request: body::<wire::SessionRewindRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::Reconcile => Ok(ApplicationRequest::SessionReconcile {
            session_id,
            request: body::<wire::SessionReconcileRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::UndoPreview => Ok(ApplicationRequest::SessionUndoPreview {
            session_id,
            request: body::<wire::SessionUndoPreviewRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::Undo => Ok(ApplicationRequest::SessionUndo {
            session_id,
            request: body::<wire::SessionUndoRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::RedoPreview => Ok(ApplicationRequest::SessionRedoPreview {
            session_id,
            request: body::<wire::SessionUndoPreviewRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::Redo => Ok(ApplicationRequest::SessionRedo {
            session_id,
            request: body::<wire::SessionUndoRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::Shell => Ok(ApplicationRequest::SessionShell {
            session_id,
            request: body::<wire::SessionShellRequestDto>(request).await?,
        }),
        SessionTurnBodyEndpoint::Compact => Ok(ApplicationRequest::SessionCompact {
            session_id,
            request: body::<CompactRequestDto>(request).await?,
        }),
    }
}

pub(super) async fn decode_permissions(
    endpoint: PermissionEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    match endpoint {
        PermissionEndpoint::PermissionList => query::permission_list(raw_query)
            .map(ApplicationRequest::PermissionList)
            .map_err(query_error_response),
        PermissionEndpoint::SandboxGrantList => session_only(&request)
            .map(ApplicationRequest::SandboxGrantList)
            .map_err(query_error_response),
        PermissionEndpoint::SandboxGrantRevoke => {
            let session = session_only(&request).map_err(query_error_response)?;
            let request = body::<wire::SandboxGrantDto>(request).await?;
            Ok(ApplicationRequest::SandboxGrantRevoke { session, request })
        }
        PermissionEndpoint::PermissionSavedList => query::saved_permission_project(raw_query)
            .map(ApplicationRequest::PermissionSavedList)
            .map_err(query_error_response),
        PermissionEndpoint::SessionPermissionCreate => {
            let session_id = session_only(&request).map_err(query_error_response)?;
            let request = body::<PermissionCreateRequestDto>(request).await?;
            Ok(ApplicationRequest::SessionPermissionCreate {
                session_id,
                request,
            })
        }
        PermissionEndpoint::SessionPermissionList => session_only(&request)
            .map(ApplicationRequest::SessionPermissionList)
            .map_err(query_error_response),
        PermissionEndpoint::SessionPermissionGet => (|| {
            let session_id = session_only(&request)?;
            let request_id = permission_id(request.uri().path())?;
            Ok(ApplicationRequest::SessionPermissionGet {
                session_id,
                request_id,
            })
        })()
        .map_err(query_error_response),
        PermissionEndpoint::SessionPermissionReply => {
            let session_id = session_only(&request).map_err(query_error_response)?;
            let request_id = permission_id(request.uri().path()).map_err(query_error_response)?;
            let request = body::<PermissionReplyRequestDto>(request).await?;
            Ok(ApplicationRequest::SessionPermissionReply {
                session_id,
                request_id,
                request,
            })
        }
    }
}
