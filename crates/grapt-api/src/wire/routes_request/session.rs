//! Request decoding for session configuration, forms, turns, and permission endpoints.

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;

use crate::wire::application::{
    ActiveFields, ApplicationRequest, FormRequest, PermissionRequest, SessionConfigRequest,
    SessionEditRequest, SessionRequest, SessionTurnRequest,
};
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

fn conditional_delete(raw_query: Option<&str>) -> Result<bool, QueryError> {
    match raw_query {
        None | Some("") => Ok(false),
        Some("if_unmodified=1") => Ok(true),
        Some(raw) if raw.contains('&') => Err(QueryError::DuplicateField),
        Some(_) => Err(QueryError::InvalidValue {
            field: "if_unmodified",
        }),
    }
}

pub(super) async fn decode_session_config(
    endpoint: SessionConfigEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    match endpoint {
        SessionConfigEndpoint::List => query::session_list(raw_query)
            .map(SessionRequest::List)
            .map(ApplicationRequest::Session)
            .map_err(query_error_response),
        SessionConfigEndpoint::Active => no_query(raw_query)
            .map(|()| {
                // Legacy clients reject unknown fields in this closed response.
                let mut fields = ActiveFields::default();
                let asked = request.headers().get_all("x-grapt-active-capabilities");
                for token in asked
                    .iter()
                    .filter_map(|value| value.to_str().ok())
                    .flat_map(|value| value.split(','))
                {
                    match token.trim() {
                        "provider-waiting" => fields.provider_waiting = true,
                        "woken-by" => fields.woken_by = true,
                        _ => {}
                    }
                }
                ApplicationRequest::Session(SessionRequest::Active(fields))
            })
            .map_err(query_error_response),
        SessionConfigEndpoint::Create => {
            // Read the launch header BEFORE the body consumes the request, and
            // refuse an unreadable one rather than defaulting it to a windowed
            // launch: a stated headless mode silently read as interactive would
            // arm the close grace against a Session that was meant to run alone.
            match no_query(raw_query).and_then(|()| launch_header::launch(request.headers())) {
                Ok(launch) => body::<SessionCreateRequestDto>(request)
                    .await
                    .map(|request| {
                        ApplicationRequest::Session(SessionRequest::Create { request, launch })
                    }),
                Err(error) => Err(query_error_response(error)),
            }
        }
        SessionConfigEndpoint::PresetGet => session_only(&request)
            .map(SessionConfigRequest::PresetGet)
            .map(ApplicationRequest::SessionConfig)
            .map_err(query_error_response),
        SessionConfigEndpoint::SandboxWorktreeConfigGet => session_only(&request)
            .map(SessionConfigRequest::SandboxWorktreeConfigGet)
            .map(ApplicationRequest::SessionConfig)
            .map_err(query_error_response),
        SessionConfigEndpoint::SubagentModelGet => session_only(&request)
            .map(SessionConfigRequest::SubagentModelGet)
            .map(ApplicationRequest::SessionConfig)
            .map_err(query_error_response),
        SessionConfigEndpoint::SubagentModelClear => session_only(&request)
            .map(SessionConfigRequest::SubagentModelClear)
            .map(ApplicationRequest::SessionConfig)
            .map_err(query_error_response),
        SessionConfigEndpoint::Get => session_only(&request)
            .map(SessionRequest::Get)
            .map(ApplicationRequest::Session)
            .map_err(query_error_response),
        SessionConfigEndpoint::Delete => session_id(request.uri().path())
            .and_then(|session_id| {
                Ok(SessionRequest::Delete {
                    session_id,
                    if_unmodified: conditional_delete(raw_query)?,
                })
            })
            .map(ApplicationRequest::Session)
            .map_err(query_error_response),
    }
}

pub(super) async fn decode_session_config_body(
    endpoint: SessionConfigBodyEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session_id = session_only(&request).map_err(query_error_response)?;
    match endpoint {
        SessionConfigBodyEndpoint::SessionRename => Ok(ApplicationRequest::SessionConfig(
            SessionConfigRequest::Rename {
                session_id,
                request: body::<wire::SessionRenameRequestDto>(request).await?,
            },
        )),
        SessionConfigBodyEndpoint::SessionAgentSelect => Ok(ApplicationRequest::SessionConfig(
            SessionConfigRequest::AgentSelect {
                session_id,
                request: body::<wire::SessionAgentSelectDto>(request).await?,
            },
        )),
        SessionConfigBodyEndpoint::SessionModelSelect => Ok(ApplicationRequest::SessionConfig(
            SessionConfigRequest::ModelSelect {
                session_id,
                request: body::<wire::SessionModelSelectDto>(request).await?,
            },
        )),
        SessionConfigBodyEndpoint::SessionPresetSelect => Ok(ApplicationRequest::SessionConfig(
            SessionConfigRequest::PresetSelect {
                session_id,
                request: body::<wire::SessionPresetSelectDto>(request).await?,
            },
        )),
        SessionConfigBodyEndpoint::SessionSandboxWorktreeConfigCreate => Ok(
            ApplicationRequest::SessionConfig(SessionConfigRequest::SandboxWorktreeConfigCreate {
                session_id,
                request: body::<wire::SandboxWorktreeConfigRequestDto>(request).await?,
            }),
        ),
        SessionConfigBodyEndpoint::SessionSubagentModelSet => Ok(
            ApplicationRequest::SessionConfig(SessionConfigRequest::SubagentModelSet {
                session_id,
                request: body::<wire::SessionModelSelectDto>(request).await?,
            }),
        ),
        SessionConfigBodyEndpoint::SideQuestion => {
            Ok(ApplicationRequest::Session(SessionRequest::SideQuestion {
                session_id,
                request: body::<wire::SideQuestionRequestDto>(request).await?,
            }))
        }
        SessionConfigBodyEndpoint::SessionFork => {
            Ok(ApplicationRequest::Session(SessionRequest::Fork {
                session_id,
                request: fork_body(request).await?,
            }))
        }
    }
}

pub(super) async fn decode_session_forms(
    endpoint: SessionFormEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    match endpoint {
        SessionFormEndpoint::FormList => session_only(&request)
            .map(FormRequest::SessionList)
            .map(ApplicationRequest::Form)
            .map_err(query_error_response),
        SessionFormEndpoint::PendingList => session_only(&request)
            .map(SessionRequest::PendingList)
            .map(ApplicationRequest::Session)
            .map_err(query_error_response),
        SessionFormEndpoint::FormCreate => {
            let session_id = session_only(&request).map_err(query_error_response)?;
            let request = body::<wire::FormCreateRequestDto>(request).await?;
            Ok(ApplicationRequest::Form(FormRequest::SessionCreate {
                session_id,
                request,
            }))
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
        let form = match endpoint {
            FormTargetEndpoint::Get => FormRequest::GlobalGet { form_id, query },
            FormTargetEndpoint::State => FormRequest::GlobalState { form_id, query },
            FormTargetEndpoint::Reply => FormRequest::GlobalReply {
                form_id,
                query,
                request: body::<wire::FormReplyRequestDto>(request).await?,
            },
            // Cancel carries no payload in the frozen contract, so it must not
            // read a body: requiring one would refuse the only call a client makes.
            FormTargetEndpoint::Cancel => FormRequest::GlobalCancel { form_id, query },
        };
        return Ok(ApplicationRequest::Form(form));
    }
    let session_id = session_only(&request).map_err(query_error_response)?;
    let form_id = form_id(request.uri().path()).map_err(query_error_response)?;
    let form = match endpoint {
        FormTargetEndpoint::Get => FormRequest::SessionGet {
            session_id,
            form_id,
        },
        FormTargetEndpoint::State => FormRequest::SessionState {
            session_id,
            form_id,
        },
        FormTargetEndpoint::Reply => FormRequest::SessionReply {
            session_id,
            form_id,
            request: body::<wire::FormReplyRequestDto>(request).await?,
        },
        FormTargetEndpoint::Cancel => FormRequest::SessionCancel {
            session_id,
            form_id,
        },
    };
    Ok(ApplicationRequest::Form(form))
}

pub(super) fn decode_session_turns(
    endpoint: SessionTurnEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, QueryError> {
    let turn = match endpoint {
        SessionTurnEndpoint::Messages => {
            let session_id = session_id(request.uri().path())?;
            let (query, view) = query::message_list(request.uri().query())?;
            SessionTurnRequest::Messages {
                session_id,
                query,
                view,
            }
        }
        SessionTurnEndpoint::Message => {
            let session_id = session_only(&request)?;
            let message_id = message_id(request.uri().path())?;
            SessionTurnRequest::Message {
                session_id,
                message_id,
            }
        }
        SessionTurnEndpoint::Snapshot => SessionTurnRequest::Snapshot {
            session_id: session_only(&request)?,
        },
    };
    Ok(ApplicationRequest::SessionTurn(turn))
}

pub(super) async fn decode_session_turn_body(
    endpoint: SessionTurnBodyEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session_id = session_only(&request).map_err(query_error_response)?;
    match endpoint {
        SessionTurnBodyEndpoint::Prompt => Ok(ApplicationRequest::SessionTurn(
            SessionTurnRequest::Prompt {
                session_id,
                request: image_prompt_body(request).await?,
            },
        )),
        SessionTurnBodyEndpoint::Interrupt => Ok(ApplicationRequest::SessionTurn(
            SessionTurnRequest::Interrupt {
                session_id,
                request: body::<InterruptRequestDto>(request).await?,
            },
        )),
        SessionTurnBodyEndpoint::RewindPreview => Ok(ApplicationRequest::SessionEdit(
            SessionEditRequest::RewindPreview {
                session_id,
                request: body::<wire::SessionRewindPreviewRequestDto>(request).await?,
            },
        )),
        SessionTurnBodyEndpoint::Rewind => Ok(ApplicationRequest::SessionEdit(
            SessionEditRequest::Rewind {
                session_id,
                request: body::<wire::SessionRewindRequestDto>(request).await?,
            },
        )),
        SessionTurnBodyEndpoint::Reconcile => Ok(ApplicationRequest::SessionEdit(
            SessionEditRequest::Reconcile {
                session_id,
                request: body::<wire::SessionReconcileRequestDto>(request).await?,
            },
        )),
        SessionTurnBodyEndpoint::UndoPreview => Ok(ApplicationRequest::SessionEdit(
            SessionEditRequest::UndoPreview {
                session_id,
                request: body::<wire::SessionUndoPreviewRequestDto>(request).await?,
            },
        )),
        SessionTurnBodyEndpoint::Undo => {
            Ok(ApplicationRequest::SessionEdit(SessionEditRequest::Undo {
                session_id,
                request: body::<wire::SessionUndoRequestDto>(request).await?,
            }))
        }
        SessionTurnBodyEndpoint::RedoPreview => Ok(ApplicationRequest::SessionEdit(
            SessionEditRequest::RedoPreview {
                session_id,
                request: body::<wire::SessionUndoPreviewRequestDto>(request).await?,
            },
        )),
        SessionTurnBodyEndpoint::Redo => {
            Ok(ApplicationRequest::SessionEdit(SessionEditRequest::Redo {
                session_id,
                request: body::<wire::SessionUndoRequestDto>(request).await?,
            }))
        }
        SessionTurnBodyEndpoint::Shell => {
            Ok(ApplicationRequest::SessionEdit(SessionEditRequest::Shell {
                session_id,
                request: body::<wire::SessionShellRequestDto>(request).await?,
            }))
        }
        SessionTurnBodyEndpoint::Compact => Ok(ApplicationRequest::SessionEdit(
            SessionEditRequest::Compact {
                session_id,
                request: body::<CompactRequestDto>(request).await?,
            },
        )),
    }
}

pub(super) async fn decode_permissions(
    endpoint: PermissionEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    let permission = match endpoint {
        PermissionEndpoint::PermissionList => query::permission_list(raw_query)
            .map(PermissionRequest::List)
            .map_err(query_error_response)?,
        PermissionEndpoint::SandboxGrantList => session_only(&request)
            .map(PermissionRequest::SandboxGrantList)
            .map_err(query_error_response)?,
        PermissionEndpoint::SandboxGrantRevoke => {
            let session = session_only(&request).map_err(query_error_response)?;
            let request = body::<wire::SandboxGrantDto>(request).await?;
            PermissionRequest::SandboxGrantRevoke { session, request }
        }
        PermissionEndpoint::PermissionSavedList => query::saved_permission_project(raw_query)
            .map(PermissionRequest::SavedList)
            .map_err(query_error_response)?,
        PermissionEndpoint::SessionPermissionCreate => {
            let session_id = session_only(&request).map_err(query_error_response)?;
            let request = body::<PermissionCreateRequestDto>(request).await?;
            PermissionRequest::SessionCreate {
                session_id,
                request,
            }
        }
        PermissionEndpoint::SessionPermissionList => session_only(&request)
            .map(PermissionRequest::SessionList)
            .map_err(query_error_response)?,
        PermissionEndpoint::SessionPermissionGet => (|| {
            let session_id = session_only(&request)?;
            let request_id = permission_id(request.uri().path())?;
            Ok(PermissionRequest::SessionGet {
                session_id,
                request_id,
            })
        })()
        .map_err(query_error_response)?,
        PermissionEndpoint::SessionPermissionReply => {
            let session_id = session_only(&request).map_err(query_error_response)?;
            let request_id = permission_id(request.uri().path()).map_err(query_error_response)?;
            let request = body::<PermissionReplyRequestDto>(request).await?;
            PermissionRequest::SessionReply {
                session_id,
                request_id,
                request,
            }
        }
    };
    Ok(ApplicationRequest::Permission(permission))
}

#[tokio::test]
async fn delete_condition_is_explicit_and_malformed_values_never_fall_back_to_plain_delete(
) -> Result<(), axum::http::Error> {
    for (uri, expected) in [
        ("/api/session/ses_rollback", Some(false)),
        ("/api/session/ses_rollback?if_unmodified=1", Some(true)),
        ("/api/session/ses_rollback?if_unmodified=0", None),
        (
            "/api/session/ses_rollback?if_unmodified=1&if_unmodified=1",
            None,
        ),
        ("/api/session/ses_rollback?other=1", None),
    ] {
        let request = Request::delete(uri);
        match decode_session_config(SessionConfigEndpoint::Delete, request.body(Body::empty())?)
            .await
        {
            Ok(ApplicationRequest::Session(SessionRequest::Delete { if_unmodified, .. })) => {
                assert_eq!(Some(if_unmodified), expected)
            }
            Err(reply) if expected.is_none() => {
                assert_eq!(reply.status(), axum::http::StatusCode::BAD_REQUEST)
            }
            other => panic!("unexpected delete decode {other:?}"),
        }
    }
    Ok(())
}
