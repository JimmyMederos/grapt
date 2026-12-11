use grapt_api::wire::{
    ApplicationFuture, FormCancelApplicationError, FormCreateApplicationError,
    FormCreateRequestDto, FormLookupApplicationError, FormReplyApplicationError,
    FormReplyRequestDto, FormResponseDto, FormStateResponseDto, NoContent,
    ProjectCurrentLocationQueryDto, SessionFormListResponseDto, SessionLookupApplicationError,
    WireId,
};
use grapt_types::{FormId, SessionId};

use crate::application::ServerApplication;
use crate::{form, global_form};

pub(super) fn session_form_list(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
) -> ApplicationFuture<SessionFormListResponseDto, SessionLookupApplicationError> {
    form::list(application, session_id.into_inner())
}

pub(super) fn global_form_get(
    application: &ServerApplication,
    form_id: WireId<FormId>,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<FormResponseDto, FormLookupApplicationError> {
    Box::pin(global_form::get(
        application.clone(),
        form_id.into_inner(),
        query,
    ))
}

pub(super) fn global_form_state(
    application: &ServerApplication,
    form_id: WireId<FormId>,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<FormStateResponseDto, FormLookupApplicationError> {
    Box::pin(global_form::state(
        application.clone(),
        form_id.into_inner(),
        query,
    ))
}

pub(super) fn global_form_reply(
    application: &ServerApplication,
    form_id: WireId<FormId>,
    query: ProjectCurrentLocationQueryDto,
    request: FormReplyRequestDto,
) -> ApplicationFuture<NoContent, FormReplyApplicationError> {
    Box::pin(global_form::reply(
        application.clone(),
        form_id.into_inner(),
        query,
        request,
    ))
}

pub(super) fn global_form_cancel(
    application: &ServerApplication,
    form_id: WireId<FormId>,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<NoContent, FormCancelApplicationError> {
    Box::pin(global_form::cancel(
        application.clone(),
        form_id.into_inner(),
        query,
    ))
}

pub(super) fn session_form_create(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    request: FormCreateRequestDto,
) -> ApplicationFuture<FormResponseDto, FormCreateApplicationError> {
    form::create_and_notify(application, session_id.into_inner(), request)
}

pub(super) fn session_form_get(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    form_id: WireId<FormId>,
) -> ApplicationFuture<FormResponseDto, FormLookupApplicationError> {
    form::get(application, session_id.into_inner(), form_id.into_inner())
}

pub(super) fn session_form_state(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    form_id: WireId<FormId>,
) -> ApplicationFuture<FormStateResponseDto, FormLookupApplicationError> {
    form::state(application, session_id.into_inner(), form_id.into_inner())
}

pub(super) fn session_form_reply(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    form_id: WireId<FormId>,
    request: FormReplyRequestDto,
) -> ApplicationFuture<NoContent, FormReplyApplicationError> {
    let application = application.clone();
    Box::pin(form::settle_off_worker(
        move || {
            form::reply(
                &application,
                session_id.into_inner(),
                form_id.into_inner(),
                request,
            )
        },
        || FormReplyApplicationError::Unknown(form::settlement_unconfirmed()),
    ))
}

pub(super) fn session_form_cancel(
    application: &ServerApplication,
    session_id: WireId<SessionId>,
    form_id: WireId<FormId>,
) -> ApplicationFuture<NoContent, FormCancelApplicationError> {
    let application = application.clone();
    Box::pin(form::settle_off_worker(
        move || form::cancel(&application, session_id.into_inner(), form_id.into_inner()),
        || FormCancelApplicationError::Unknown(form::settlement_unconfirmed()),
    ))
}
