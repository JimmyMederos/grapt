//! Session context composition: non-secret entries are durable; capabilities
//! are write-only, process-private custody and are never a persisted identity.

use grapt_api::wire::{
    ApplicationFuture, InstructionEntryKeyDto, InstructionEntryListDto, InstructionEntryPutDto,
    InstructionInspectionDto, NoContent, SessionCapabilityPutDto, SessionLookupApplicationError,
};
use grapt_runtime::SessionPortError;
use grapt_session::instruction::InstructionService;
use grapt_session::SessionStoreError;
use grapt_types::{
    ClockAuthority, DeterministicAuthorities, IdAuthority, InstructionKey, SessionId,
};
use serde_json::{json, Value};
use std::time::Duration;

use super::support::{decode, invalid, not_found};
use super::ServerApplication;
use crate::writer_refusal::{lookup_refusal, WriterRefusal};

impl ServerApplication {
    // Composition still owns a shared inbox until the final gateway cutover.
    pub(crate) fn control_gateway(&self) -> grapt_session::inbox::InboxGateway {
        self.inbox_gateway()
    }

    pub(crate) fn control_record(
        &self,
        session: &SessionId,
    ) -> Result<grapt_session::SessionRecord, SessionLookupApplicationError> {
        let record = stored_record(self, session)?;
        if let Some(launch) = record.launch {
            self.coordination.remember_launch(session, launch);
        }
        Ok(record)
    }
}

/// How long a deletion waits for the Session's interrupted work to settle.
const SETTLE_TRIES: u32 = 100;
const SETTLE_STEP: Duration = Duration::from_millis(100);

/// How long a deletion waits for readers to leave the WAL it must empty.
const SCRUB_WAIT: Duration = Duration::from_secs(5);

/// Delete the session and erase its history, then release its process-private
/// resources. A turn still running would write text back after the erasure, so
/// it is interrupted first and the deletion waits for it to settle.
pub(crate) fn delete_session(
    application: &ServerApplication,
    session: SessionId,
    if_unmodified: bool,
) -> Result<NoContent, SessionLookupApplicationError> {
    stored_record(application, &session)?;
    if if_unmodified {
        erase(application, &session, true)?.map_err(refused)?;
    } else {
        let mut tries = 0;
        loop {
            application
                .executor
                .interrupt(&session, None)
                .map_err(refused)?;
            application.executor.close_terminals(&session);
            match erase(application, &session, false)? {
                Ok(()) => break,
                Err(_) if tries < SETTLE_TRIES => tries += 1,
                Err(busy) => {
                    return Err(refused(format!(
                        "The session is still stopping and was not deleted; try again in a few seconds ({busy})."
                    )));
                }
            }
            std::thread::sleep(SETTLE_STEP);
        }
    }
    if !application.control_gateway().scrub_wal_blocking(SCRUB_WAIT) {
        crate::diagnostics::report(
            "a reader still holds the database log; deleted session text leaves it when the reader finishes"
                .to_owned(),
        );
    }
    application.executor.close_terminals(&session);
    remove_session(application, &session);
    Ok(NoContent)
}

/// Why a Session cannot be erased yet.
#[derive(Debug, thiserror::Error)]
enum Busy {
    #[error(transparent)]
    Admitted(#[from] grapt_engine::wake_custody::IdleReservationError),
    #[error("Session is active")]
    Running,
}

/// One attempt to erase an idle Session.
fn erase(
    application: &ServerApplication,
    session: &SessionId,
    if_unmodified: bool,
) -> Result<Result<(), Busy>, SessionLookupApplicationError> {
    let app = application.clone();
    let target = session.clone();
    application
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            let authorities = DeterministicAuthorities::new(&*app.clock, &*app.ids);
            let _idle = match app.coordination.wake_slots.reserve_idle(&target) {
                Ok(idle) => idle,
                Err(busy) => return Ok(Err(busy.into())),
            };
            let active = app.executor.active_executions();
            if active.iter().any(|(id, _)| id == &target) {
                return Ok(Err(Busy::Running));
            }
            let artifacts = app.executor.artifacts();
            if !if_unmodified {
                return grapt_session::delete_session(
                    inbox.store_mut(),
                    artifacts,
                    &authorities,
                    &target,
                )
                .map(|_| Ok(()))
                .map_err(refused);
            }
            let _unwatched = app
                .hub
                .windows()
                .reserve_unwatched(&target)
                .ok_or_else(|| refused("Session has an attached window"))?;
            grapt_session::delete_unmodified_session(
                inbox.store_mut(),
                artifacts,
                &authorities,
                &target,
            )
            .map(|_| Ok(()))
            .map_err(refused)
        })
        .map_err(lookup_refusal)?
}

fn remove_session(application: &ServerApplication, session: &SessionId) {
    application.mcp.end_resource_subscriptions(Some(session));
    match application.permissions.capabilities.lock() {
        Ok(mut custody) => custody.remove(session),
        Err(poisoned) => poisoned.into_inner().remove(session),
    }
}

pub(crate) fn retire_producer(application: &ServerApplication, session: &SessionId) {
    application.mcp.end_resource_subscriptions(Some(session));
    match application.permissions.capabilities.lock() {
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
    application
        .verify_session_carry(session)
        .map_err(WriterRefusal::lookup)?;
    Ok(record)
}

/// A read route's lookup: the record, with the structural carry check only.
/// Every carried byte the route serves is digested by the fetch that reads it.
pub(crate) fn require_readable_session(
    application: &super::application_read::ApplicationRead<'_, '_>,
    session: &SessionId,
) -> Result<(), SessionLookupApplicationError> {
    projected_record(application, session)?;
    application
        .verify_session_carry_for_read(session)
        .map_err(refused)
}

pub(super) fn projected_record(
    application: &super::application_read::ApplicationRead<'_, '_>,
    session: &SessionId,
) -> Result<grapt_session::SessionRecord, SessionLookupApplicationError> {
    grapt_session::SessionStore::over(application.inbox().store())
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

pub(super) fn stored_record(
    application: &ServerApplication,
    session: &SessionId,
) -> Result<grapt_session::SessionRecord, SessionLookupApplicationError> {
    read_record(application, session, |store, target| store.record(target))
}

/// The record a descendant's permissions are limited by; see
/// [`grapt_session::SessionStore::ancestor`].
pub(crate) fn ancestor_record(
    application: &ServerApplication,
    session: &SessionId,
) -> Result<grapt_session::SessionRecord, SessionLookupApplicationError> {
    read_record(application, session, |store, target| store.ancestor(target))
}

fn read_record(
    application: &ServerApplication,
    session: &SessionId,
    read: fn(
        &grapt_session::SessionStore<'_>,
        &SessionId,
    ) -> Result<grapt_session::SessionRecord, SessionStoreError>,
) -> Result<grapt_session::SessionRecord, SessionLookupApplicationError> {
    let target = session.clone();
    // Mutation preflights and post-commit acknowledgments must work even
    // while every independent reader is leased.
    application
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            read(&grapt_session::SessionStore::over(inbox.store()), &target)
        })
        .map_err(lookup_refusal)?
        .map_err(|source| record_refusal(SessionPortError::Read { source }, session))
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
        .map_err(WriterRefusal::lookup)?;
    prepare_binding(application, &session).map_err(WriterRefusal::lookup)?;
    let binding = prepare_config_binding(application, &session, &request)?;
    let app = application.clone();
    let target = session.clone();
    let attention = application
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            commit_capability(&app, inbox, &target, principal, &request, binding)
        })
        .map_err(lookup_refusal)??;
    if let Some(attention) = attention {
        attention.clear(&session);
    }
    Ok(NoContent)
}

fn prepare_config_binding(
    application: &ServerApplication,
    session: &SessionId,
    request: &SessionCapabilityPutDto,
) -> Result<
    Option<(grapt_session::config_binding::ConfigBinding, String)>,
    SessionLookupApplicationError,
> {
    let Some(path) = request.config_path().as_present() else {
        return Ok(None);
    };
    let target = session.clone();
    let path = path.as_str().to_owned();
    let (binding, directory) = application
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            let (project, agent) =
                super::session_config::identity(inbox, &target).map_err(refused)?;
            let record = grapt_session::SessionStore::over(inbox.store())
                .record(&target)
                .map_err(refused)?;
            let binding = grapt_session::config_binding::ConfigBinding {
                path,
                project,
                agent,
            };
            Ok::<_, SessionLookupApplicationError>((
                binding,
                record.placement.directory().to_owned(),
            ))
        })
        .map_err(lookup_refusal)??;
    super::session_config::document(
        &binding,
        session,
        std::path::Path::new(&directory),
        std::path::Path::new(&application.catalog_snapshot().directory),
    )
    .map_err(refused)?;
    Ok(Some((binding, directory)))
}

fn commit_capability(
    application: &ServerApplication,
    inbox: &mut grapt_session::inbox::LentInbox<'_>,
    session: &SessionId,
    principal: grapt_api::SealedPrincipal,
    request: &SessionCapabilityPutDto,
    binding: Option<(grapt_session::config_binding::ConfigBinding, String)>,
) -> Result<
    Option<std::sync::Arc<crate::continuity_attention::ContinuityAttention>>,
    SessionLookupApplicationError,
> {
    // Mail writers use the same writer-before-custody order.
    let mut custody = application
        .permissions
        .capabilities
        .lock()
        .map_err(|_| refused("StateEngine capability custody lock is poisoned"))?;
    let capability = request.capability().get().expose();
    custody.check_put(session, capability).map_err(refused)?;
    if let Some((binding, directory)) = binding {
        let (project, agent) = super::session_config::identity(inbox, session).map_err(refused)?;
        let record = grapt_session::SessionStore::over(inbox.store())
            .record(session)
            .map_err(refused)?;
        if (project, agent) != (binding.project.clone(), binding.agent.clone())
            || directory != record.placement.directory()
        {
            return Err(refused(
                "Session config binding changed while validating; retry",
            ));
        }
        let authorities = DeterministicAuthorities::new(&*application.clock, &*application.ids);
        grapt_session::config_binding::bind(inbox.store_mut(), &authorities, session, binding)
            .map_err(refused)?;
        application.mcp.end_resource_subscriptions(Some(session));
    }
    revoke_native_target(application, inbox, session)?;
    select_binding(application, inbox, session).map_err(refused)?;
    custody.put(session.clone(), capability).map_err(refused)?;
    custody.native_principals.insert(session.clone(), principal);
    let attention = custody.attention.clone();
    drop(custody);
    application.executor.invalidate_config(session);
    Ok(attention)
}

/// Inspect the last durable capture without resampling files or changing epochs.
/// Session-entry values (including private seat packets) are deliberately absent.
pub(crate) fn inspect(
    application: &ServerApplication,
    session: SessionId,
) -> ApplicationFuture<InstructionInspectionDto, SessionLookupApplicationError> {
    application.read_projection(
        move |read| {
            require_instruction_read(read, &session)?;
            let current =
                InstructionService::current(read.inbox().store(), &session).map_err(refused)?;
            crate::instructions::warn_skipped(&current.skipped);
            let captured = current.values.is_some();
            let mut ambient = String::new();
            let mut keys = Vec::new();
            for entry in current.values.into_iter().flatten() {
                if entry.key.as_str() == "core/instructions" {
                    ambient = entry.value;
                }
                keys.push(entry.key.as_str().to_owned());
            }
            decode(json!({"captured":captured,"ambient":ambient,"keys":keys})).map_err(refused)
        },
        |_| SessionLookupApplicationError::Unavailable,
    )
}

pub(crate) fn entries(
    application: &ServerApplication,
    session: SessionId,
) -> ApplicationFuture<InstructionEntryListDto, SessionLookupApplicationError> {
    application.read_projection(
        move |read| {
            require_instruction_read(read, &session)?;
            let entries =
                InstructionService::entries(read.inbox().store(), &session).map_err(refused)?;
            let mut data = Vec::with_capacity(entries.len());
            for entry in entries {
                // A corrupt stored JSON value must fail the read.
                let value: grapt_api::wire::InstructionJsonDto =
                    serde_json::from_str(&entry.value).map_err(refused)?;
                data.push(json!({"key":entry.key.as_str(), "value":value}));
            }
            decode(json!({"data":data})).map_err(refused)
        },
        |_| SessionLookupApplicationError::Unavailable,
    )
}

fn require_instruction_read(
    read: &super::application_read::ApplicationRead<'_, '_>,
    session: &SessionId,
) -> Result<(), SessionLookupApplicationError> {
    projected_record(read, session)?;
    read.verify_carry(session, super::carry::Depth::Digest)
        .map_err(refused)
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
    let rebind = key.as_str() == "stateengine-identity";
    let app = application.clone();
    let target = session.clone();
    application
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            if rebind {
                revoke_native_target(&app, inbox, &target)?;
            }
            InstructionService::put_entry(inbox.store_mut(), &target, &key, &value, updated_ms)
                .map_err(refused)?;
            if rebind {
                retire_producer(&app, &target);
            }
            Ok::<_, SessionLookupApplicationError>(())
        })
        .map_err(lookup_refusal)??;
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
    let rebind = key.as_str() == "stateengine-identity";
    let app = application.clone();
    let target = session.clone();
    application
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            if rebind {
                revoke_native_target(&app, inbox, &target)?;
            }
            InstructionService::remove_entry(inbox.store_mut(), &target, &key, updated_ms)
                .map_err(refused)?;
            if rebind {
                retire_producer(&app, &target);
            }
            Ok::<_, SessionLookupApplicationError>(())
        })
        .map_err(lookup_refusal)??;
    Ok(NoContent)
}

fn revoke_native_target(
    application: &ServerApplication,
    inbox: &mut grapt_session::inbox::LentInbox<'_>,
    session: &SessionId,
) -> Result<(), SessionLookupApplicationError> {
    if application.external_host {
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

/// Prepare peer writers through the same carry admission as any Session mutation.
fn prepare_binding(
    application: &ServerApplication,
    session: &SessionId,
) -> Result<(), crate::writer_refusal::WriterRefusal> {
    use crate::writer_refusal::{job_refusal, WriterRefusal};
    if application.external_host {
        let target = session.clone();
        let superseded = application
            .control_gateway()
            .exclusive_blocking(move |inbox| inbox.native_notice_superseded(&target))
            .map_err(WriterRefusal::Gateway)?
            .map_err(|error| job_refusal(&error, error.to_string()))?;
        for peer in superseded {
            application.ensure_session_writer(&peer)?;
        }
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum BindingSelectionError {
    #[error("{0}")]
    Identity(#[from] super::session_config::SessionConfigError),
    #[error("{0}")]
    Instructions(#[from] grapt_session::instruction::InstructionError),
    #[error("native notice binding is absent")]
    MissingBinding,
    #[error("native identity key")]
    InvalidKey,
    #[error("{0}")]
    Write(#[from] grapt_store::WriteError),
    #[error("{0}")]
    EventId(#[from] super::IdentityMintError),
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
}

/// Capability replacement establishes a new target; old notices keep their old fence.
fn select_binding(
    application: &ServerApplication,
    inbox: &mut grapt_session::inbox::LentInbox<'_>,
    session: &SessionId,
) -> Result<(), BindingSelectionError> {
    if !application.external_host {
        return Ok(());
    }
    super::session_config::identity(inbox, session)?;
    let raw = grapt_session::instruction::InstructionService::entries(inbox.store(), session)?
        .into_iter()
        .find(|entry| entry.key.as_str() == "stateengine-identity")
        .ok_or(BindingSelectionError::MissingBinding)?
        .value;
    let expectation = grapt_store::MailBindingExpectation::new(
        grapt_types::InstructionKey::new("stateengine-identity")
            .ok_or(BindingSelectionError::InvalidKey)?,
        raw,
    )?;
    let event = application.mint_event()?;
    let superseded = inbox.native_notice_superseded(session)?;
    for old in &superseded {
        let aggregate = grapt_store::AggregateId::Session(old.clone());
        // A peer selected since preflight must be prepared on a fresh request;
        // never bypass carry verification by electing it under this lock.
        inbox.store().fencing_token(&aggregate)?;
    }
    inbox.select_native_mail_target(
        session,
        &superseded,
        &expectation.fingerprint(),
        &event,
        application.clock.now().as_millis(),
    )?;
    Ok(())
}
