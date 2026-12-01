//! Session context composition: non-secret entries are durable; capabilities
//! are write-only, process-private custody and are never a persisted identity.

use grapt_api::u3a::{
    InstructionEntryKeyDto, InstructionEntryListDto, InstructionEntryPutDto, NoContent,
    SessionCapabilityPutDto, SessionLookupApplicationError,
};
use grapt_instruction::InstructionService;
use grapt_runtime::{SessionPortError, SessionPorts};
use grapt_session::SessionStoreError;
use grapt_types::{
    ClockAuthority, DeterministicAuthorities, IdAuthority, InstructionKey, SessionId,
};
use serde_json::{json, Value};

use super::support::{decode, invalid, not_found};
use super::ServerApplication;

/// Delete the durable session before releasing its process-private resources.
pub(crate) fn delete_session(
    application: &ServerApplication,
    session: SessionId,
) -> Result<NoContent, SessionLookupApplicationError> {
    if application.get_record(&session).is_err() {
        return Err(SessionLookupApplicationError::SessionNotFound(not_found(
            &session,
        )));
    }
    application
        .executor
        .interrupt(&session, None)
        .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))?;
    let authorities = DeterministicAuthorities::new(&*application.clock, &*application.ids);
    {
        let mut inbox = application.lock_inbox();
        grapt_session::delete_session(inbox.store_mut(), &authorities, &session)
    }
    .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))?;
    application.executor.close_terminals(&session);
    remove_session(application, &session);
    Ok(NoContent)
}

fn remove_session(application: &ServerApplication, session: &SessionId) {
    application.mcp.end_resource_subscriptions(Some(session));
    match application.session_capabilities.lock() {
        Ok(mut custody) => custody.remove(session),
        Err(poisoned) => poisoned.into_inner().remove(session),
    }
    if let Some(native) = &application.native_mail {
        native.retire(session);
    }
}

pub(crate) fn retire_producer(application: &ServerApplication, session: &SessionId) {
    application.mcp.end_resource_subscriptions(Some(session));
    match application.session_capabilities.lock() {
        Ok(mut custody) => custody.retire_producer(session),
        Err(poisoned) => poisoned.into_inner().retire_producer(session),
    }
}

fn refused(error: impl ToString) -> SessionLookupApplicationError {
    SessionLookupApplicationError::InvalidRequest(invalid(error))
}

pub(crate) fn require_session(
    application: &ServerApplication,
    session: &SessionId,
) -> Result<(), SessionLookupApplicationError> {
    session_record(application, session).map(|_| ())
}

pub(crate) fn session_record(
    application: &ServerApplication,
    session: &SessionId,
) -> Result<grapt_session::SessionRecord, SessionLookupApplicationError> {
    let record = stored_record(application, session)?;
    application.verify_session_carry(session).map_err(refused)?;
    Ok(record)
}

/// A read route's lookup: the record, with the structural carry check only.
/// Every carried byte the route serves is digested by the fetch that reads it.
pub(crate) fn require_readable_session(
    application: &super::application_read::ApplicationRead<'_>,
    session: &SessionId,
) -> Result<(), SessionLookupApplicationError> {
    projected_record(application, session)?;
    application
        .verify_session_carry_for_read(session)
        .map_err(refused)
}

pub(super) fn projected_record(
    application: &super::application_read::ApplicationRead<'_>,
    session: &SessionId,
) -> Result<grapt_session::SessionRecord, SessionLookupApplicationError> {
    grapt_session::SessionStore::over(application.lock_inbox().store())
        .record(session)
        .map_err(|source| record_refusal(SessionPortError::Read { source }, session))
}

fn record_refusal(error: SessionPortError, session: &SessionId) -> SessionLookupApplicationError {
    match error {
        SessionPortError::Read {
            source: SessionStoreError::Unknown { .. },
        } => SessionLookupApplicationError::SessionNotFound(not_found(session)),
        other => refused(other),
    }
}

fn stored_record(
    application: &ServerApplication,
    session: &SessionId,
) -> Result<grapt_session::SessionRecord, SessionLookupApplicationError> {
    let authorities = DeterministicAuthorities::new(&*application.clock, &*application.ids);
    SessionPorts::new(
        &mut crate::dogfood::hold_inbox(&application.inbox),
        &authorities,
    )
    .get(session)
    .map_err(|error| record_refusal(error, session))
}

pub(crate) fn capability(
    application: &ServerApplication,
    principal: grapt_api::SealedPrincipal,
    session: SessionId,
    request: SessionCapabilityPutDto,
) -> Result<NoContent, SessionLookupApplicationError> {
    require_session(application, &session)?;
    application
        .ensure_session_writer(&session)
        .map_err(refused)?;
    super::host_control::prepare_binding(application, &session).map_err(refused)?;
    // Existing mail readers take inbox before capability custody too. Keep that
    // order while publishing the durable selection and process-private secret.
    let mut inbox = application.lock_inbox();
    let mut held = application
        .session_capabilities
        .lock()
        .map_err(|_| refused("StateEngine capability custody lock is poisoned"))?;
    held.check_put(&session, request.capability().get().expose())
        .map_err(refused)?;
    if let Some(path) = request.config_path().as_present() {
        let (project, agent) =
            super::session_config::identity(&inbox, &session).map_err(refused)?;
        let binding = grapt_session::config_binding::ConfigBinding {
            path: path.as_str().to_owned(),
            project,
            agent,
        };
        let record = grapt_session::SessionStore::over(inbox.store())
            .record(&session)
            .map_err(refused)?;
        super::session_config::document(
            &binding,
            &session,
            std::path::Path::new(record.placement.directory()),
            std::path::Path::new(&application.catalog_snapshot().directory),
        )
        .map_err(refused)?;
        let authorities = DeterministicAuthorities::new(&*application.clock, &*application.ids);
        grapt_session::config_binding::bind(inbox.store_mut(), &authorities, &session, binding)
            .map_err(refused)?;
        application.mcp.end_resource_subscriptions(Some(&session));
    }
    revoke_native_target(application, &mut inbox, &session)?;
    super::host_control::select_binding(application, &mut inbox, &session).map_err(refused)?;
    held.put(session.clone(), request.capability().get().expose())
        .map_err(refused)?;
    held.native_principals
        .insert(session.clone(), principal.clone());
    let attention = held.attention.clone();
    drop(held);
    application.executor.invalidate_config(&session);
    drop(inbox);
    if let Some(attention) = attention {
        attention.clear(&session);
    }
    native_binding_changed(application, &session);
    Ok(NoContent)
}

/// Inspect the last durable capture without resampling files or changing epochs.
/// Session-entry values (including private seat packets) are deliberately absent.
pub(crate) fn inspect(
    application: &ServerApplication,
    session: SessionId,
) -> Result<grapt_api::u3a::InstructionInspectionDto, SessionLookupApplicationError> {
    require_session(application, &session)?;
    let inbox = application.lock_inbox();
    let current = InstructionService::current(inbox.store(), &session).map_err(refused)?;
    super::instructions::warn_skipped(&current.skipped);
    let current = current.values;
    let captured = current.is_some();
    let mut ambient = String::new();
    let mut keys = Vec::new();
    for entry in current.into_iter().flatten() {
        if entry.key.as_str() == "core/instructions" {
            ambient = entry.value;
        }
        keys.push(entry.key.as_str().to_owned());
    }
    decode(json!({"captured":captured,"ambient":ambient,"keys":keys})).map_err(refused)
}

pub(crate) fn entries(
    application: &ServerApplication,
    session: SessionId,
) -> Result<InstructionEntryListDto, SessionLookupApplicationError> {
    require_session(application, &session)?;
    let inbox = application.lock_inbox();
    let entries = InstructionService::entries(inbox.store(), &session).map_err(refused)?;
    let mut data = Vec::with_capacity(entries.len());
    for entry in entries {
        // A corrupt stored JSON value is not an absent entry or an empty list.
        let value: grapt_api::u3a::InstructionJsonDto =
            serde_json::from_str(&entry.value).map_err(refused)?;
        data.push(json!({"key":entry.key.as_str(), "value":value}));
    }
    decode(json!({"data":data})).map_err(refused)
}

pub(crate) fn put(
    application: &ServerApplication,
    session: SessionId,
    key: InstructionEntryKeyDto,
    request: InstructionEntryPutDto,
) -> Result<NoContent, SessionLookupApplicationError> {
    require_session(application, &session)?;
    let key =
        InstructionKey::new(key.as_str()).ok_or_else(|| refused("instruction key invalid"))?;
    let value = request
        .value()
        .as_value()
        .map_or(Value::Null, |value| value.value().clone());
    let value = serde_json::to_string(&value).map_err(refused)?;
    let updated_ms = application.clock.now().as_millis();
    let mut inbox = application.lock_inbox();
    if key.as_str() == "stateengine-identity" {
        revoke_native_target(application, &mut inbox, &session)?;
    }
    InstructionService::put_entry(inbox.store_mut(), &session, &key, &value, updated_ms)
        .map_err(refused)?;
    if key.as_str() == "stateengine-identity" {
        retire_producer(application, &session);
    }
    drop(inbox);
    if key.as_str() == "stateengine-identity" {
        native_binding_changed(application, &session);
    }
    Ok(NoContent)
}

pub(crate) fn remove(
    application: &ServerApplication,
    session: SessionId,
    key: InstructionEntryKeyDto,
) -> Result<NoContent, SessionLookupApplicationError> {
    require_session(application, &session)?;
    let key =
        InstructionKey::new(key.as_str()).ok_or_else(|| refused("instruction key invalid"))?;
    let updated_ms = application.clock.now().as_millis();
    let mut inbox = application.lock_inbox();
    if key.as_str() == "stateengine-identity" {
        revoke_native_target(application, &mut inbox, &session)?;
    }
    InstructionService::remove_entry(inbox.store_mut(), &session, &key, updated_ms)
        .map_err(refused)?;
    if key.as_str() == "stateengine-identity" {
        retire_producer(application, &session);
    }
    drop(inbox);
    if key.as_str() == "stateengine-identity" {
        native_binding_changed(application, &session);
    }
    Ok(NoContent)
}

fn revoke_native_target(
    application: &ServerApplication,
    inbox: &mut grapt_inbox::Inbox,
    session: &SessionId,
) -> Result<(), SessionLookupApplicationError> {
    if application.native_mail.is_some() || application.external_host {
        let event = format!("evt_{}", application.ids.mint().as_str())
            .parse()
            .map_err(refused)?;
        let created_ms = application.clock.now().as_millis();
        inbox
            .revoke_native_mail_target(session, &event, created_ms)
            .map_err(refused)?;
    }
    Ok(())
}

fn native_binding_changed(application: &ServerApplication, session: &SessionId) {
    if let Some(native) = &application.native_mail {
        native.invalidate(session);
        // Registration never reverses the authenticated route's committed binding.
        // Missing capability or capacity is explicit unavailable on preparation;
        // no remote operation is performed by this synchronous route.
        let _registered = native.plan(session);
    }
}
