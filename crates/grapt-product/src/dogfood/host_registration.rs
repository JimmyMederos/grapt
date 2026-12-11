//! Resolve the exact registration and process incarnation used by host control.
use std::path::Path;

use grapt_api::wire::{HostServiceIdentityDto, SessionPromptApplicationError};
use grapt_service::{
    FileRegistrationStore, LockAttemptPolicy, RegistrationRecord, RegistrationStore,
};
use grapt_store::OsRandomIds;
use serde_json::json;

use super::wire_dto::{conflict, decode};

pub(crate) fn refusal(reason: impl ToString) -> SessionPromptApplicationError {
    SessionPromptApplicationError::Conflict(conflict(reason))
}

pub(crate) fn service_identity(
    service_root: &Path,
    ids: &OsRandomIds,
) -> Result<HostServiceIdentityDto, SessionPromptApplicationError> {
    let policy = LockAttemptPolicy::new(1)
        .ok_or_else(|| refusal("service identity read bound is invalid"))?;
    let bytes = FileRegistrationStore::new(service_root.join("registration"), policy)
        .read()
        .map_err(refusal)?
        .ok_or_else(|| refusal("service registration is absent"))?;
    let record = RegistrationRecord::decode(&bytes).map_err(refusal)?;
    if record.owner().pid().value() != std::process::id() {
        return Err(refusal(
            "service registration no longer identifies this process",
        ));
    }
    // Registration is retired on clean stop, but the seeded application
    // identity is fresh even when the next registration reuses its fields.
    let incarnation = grapt_types::service::ServiceInstanceId::new(ids.instance())
        .ok_or_else(|| refusal("service incarnation identity is invalid"))?;
    decode(json!({
        "incarnation":incarnation.as_str(),
        "serviceInstance":record.owner().instance().as_str(),
        "generation":record.owner().generation().value(),
        "registrationVersion":record.version().as_str(),
    }))
    .map_err(refusal)
}
