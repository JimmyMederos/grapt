//! Pending Session and global forms at a resolved location.
use crate::application::{
    support::{decode, invalid},
    ServerApplication,
};
use crate::saved_location;
use grapt_api::wire::{
    ApplicationFuture, FormListResponseDto, InvalidRequestErrorDto, ProjectCurrentLocationQueryDto,
};
use serde_json::json;

pub(crate) fn list(
    application: ServerApplication,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<FormListResponseDto, InvalidRequestErrorDto> {
    Box::pin(async move {
        let location = saved_location::resolve_for(&application, &query)
            .await
            .map_err(invalid)?;
        let selected = grapt_types::LocationRef::new(&location.directory, None).map_err(invalid)?;
        let data = crate::application::read_projection::on_inbox_writer(
            &application.control_gateway(),
            move |inbox| forms_at(inbox.store(), &selected),
        )
        .await
        .map_err(invalid)?;
        decode(json!({"location": location.wire(), "data": data})).map_err(invalid)
    })
}

#[derive(Debug, thiserror::Error)]
enum FormCatalogError {
    #[error("{0}")]
    Dispatch(#[from] crate::application::read_projection::InboxDispatchError),
    #[error("{0}")]
    SessionForms(#[from] grapt_store::form::catalog::FormCatalogError),
    #[error("{0}")]
    Session(#[from] grapt_session::SessionStoreError),
    #[error("{0}")]
    GlobalForms(#[from] grapt_store::form::FormError),
}

fn forms_at(
    store: &grapt_store::EventStore,
    selected: &grapt_types::LocationRef,
) -> Result<Vec<serde_json::Value>, FormCatalogError> {
    let mut data = Vec::new();
    let sessions = grapt_session::SessionStore::over(store);
    for form in grapt_store::form::catalog::pending_forms(store)? {
        // A server one Session's client added asks that Session alone.
        if grapt_extensions::mcp::elicitation::is_elicitation(&form.info) {
            continue;
        }
        let owner = sessions.record(&form.session)?;
        if owner.placement.canonical_id() == selected.canonical_id() {
            data.push(form.info);
        }
    }
    for form in grapt_store::form::global_catalog::pending_global_forms(store)? {
        if form.binding.location.canonical_id() == selected.canonical_id() {
            data.push(crate::global_form::projected_info(form));
        }
    }
    Ok(data)
}
