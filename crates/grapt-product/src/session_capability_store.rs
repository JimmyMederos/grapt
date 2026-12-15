//! Bounded custody for process-private StateEngine capabilities.
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use grapt_api::wire::{ContinuityAttentionInfo, ContinuityDegradedReason};

use grapt_session::instruction::InstructionService;
use grapt_types::{LocationRef, Secret, SessionId};
use serde_json::{json, Value};

use crate::continuity_attention::HELD;

const MAX_RESUME_SESSIONS: usize = 32;
const MAX_RESUME_BYTES: usize = 1_048_576;

/// Completed checkpoints ordered by publication. Eviction only forgets the
/// local cursor, so the next refresh obtains a full resume.
#[derive(Debug)]
pub(crate) struct ResumeCache<T> {
    entries: VecDeque<(SessionId, Arc<T>, usize)>,
    bytes: usize,
}

impl<T> Default for ResumeCache<T> {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
        }
    }
}

impl<T> ResumeCache<T> {
    pub(crate) fn get(&self, session: &SessionId) -> Option<&Arc<T>> {
        self.entries
            .iter()
            .find(|(owner, _, _)| owner == session)
            .map(|(_, value, _)| value)
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn remove(&mut self, session: &SessionId) {
        if let Some(index) = self
            .entries
            .iter()
            .position(|(owner, _, _)| owner == session)
        {
            if let Some((_, _, bytes)) = self.entries.remove(index) {
                self.bytes -= bytes;
            }
        }
    }

    pub(crate) fn insert(
        &mut self,
        session: SessionId,
        value: T,
        bytes: usize,
    ) -> Result<(), grapt_session::execution::ContinuityFailure> {
        if bytes > MAX_RESUME_BYTES {
            return Err(grapt_session::execution::ContinuityFailure::Bounds);
        }
        self.remove(&session);
        while self.entries.len() >= MAX_RESUME_SESSIONS || self.bytes + bytes > MAX_RESUME_BYTES {
            let Some((_, _, evicted)) = self.entries.pop_front() else {
                return Err(grapt_session::execution::ContinuityFailure::Bounds);
            };
            self.bytes -= evicted;
        }
        self.entries.push_back((session, Arc::new(value), bytes));
        self.bytes += bytes;
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct SessionCapabilityStore<ResumeProof> {
    pub(crate) values: BTreeMap<SessionId, Arc<Secret<String>>>,
    /// Resource ownership only, bounded by the same 128 capability Sessions.
    /// Replacing a binding invalidates even tokens held by an older refresh.
    pub(crate) producer_bindings: BTreeMap<SessionId, Arc<std::sync::atomic::AtomicBool>>,
    pub(crate) native_principals: BTreeMap<SessionId, grapt_api::SealedPrincipal>,
    /// A verified remote identity lives as long as the capability that earned it.
    pub(crate) resume_principals: BTreeMap<SessionId, crate::continuity_principal::Principal>,
    pub(crate) resumes: ResumeCache<ResumeProof>,
    pub(crate) packets: crate::continuity_packet::Cache,
    /// Where each Session's continuity level is published.
    pub(crate) attention: Option<Arc<crate::continuity_attention::ContinuityAttention>>,
    bytes: usize,
}

impl<ResumeProof> Default for SessionCapabilityStore<ResumeProof> {
    fn default() -> Self {
        Self {
            values: BTreeMap::new(),
            producer_bindings: BTreeMap::new(),
            native_principals: BTreeMap::new(),
            resume_principals: BTreeMap::new(),
            resumes: ResumeCache::default(),
            packets: Default::default(),
            attention: None,
            bytes: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum CapabilityPutError {
    #[error("StateEngine capability exceeds 64 KiB")]
    ExceedsSize,
    #[error("StateEngine capability session bound reached")]
    SessionBound,
    #[error("StateEngine capability aggregate byte bound reached")]
    AggregateByteBound,
}

#[derive(Debug, thiserror::Error)]
enum RebindSeedError {
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    Session(#[from] grapt_session::SessionStoreError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum CapabilityMetadataError {
    #[error("StateEngine binding could not be read")]
    StoreUnreadable,
    #[error("StateEngine rebind required")]
    RebindRequired,
    #[error("StateEngine binding is unreadable; rebind required")]
    UnreadableBinding,
}

impl<ResumeProof> SessionCapabilityStore<ResumeProof> {
    pub(crate) fn check_put(
        &self,
        session: &SessionId,
        capability: &str,
    ) -> Result<usize, CapabilityPutError> {
        if capability.len() > 65_536 {
            return Err(CapabilityPutError::ExceedsSize);
        }
        let prior = self.values.get(session);
        if prior.is_none() && self.values.len() >= 128 {
            return Err(CapabilityPutError::SessionBound);
        }
        let bytes = self.bytes - prior.map_or(0, |value| value.expose().len()) + capability.len();
        if bytes > 1_048_576 {
            return Err(CapabilityPutError::AggregateByteBound);
        }
        Ok(bytes)
    }
    pub(crate) fn put(
        &mut self,
        session: SessionId,
        capability: &str,
    ) -> Result<(), CapabilityPutError> {
        let bytes = self.check_put(&session, capability)?;
        if let Some(previous) = self.producer_bindings.insert(
            session.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        ) {
            previous.store(false, std::sync::atomic::Ordering::Release);
        }
        self.values.insert(
            session.clone(),
            Arc::new(Secret::new(capability.to_owned())),
        );
        self.native_principals.remove(&session);
        self.bytes = bytes;
        self.resume_principals.remove(&session);
        self.resumes.remove(&session);
        self.packets.remove(&session);
        Ok(())
    }
    pub(crate) fn retire_producer(&mut self, session: &SessionId) {
        if let Some(token) = self.producer_bindings.remove(session) {
            token.store(false, std::sync::atomic::Ordering::Release);
        }
    }
    pub(crate) fn remove(&mut self, session: &SessionId) {
        self.retire_producer(session);
        if let Some(capability) = self.values.remove(session) {
            self.bytes -= capability.expose().len();
        }
        self.native_principals.remove(session);
        self.resume_principals.remove(session);
        self.resumes.remove(session);
        self.packets.remove(session);
    }
}

/// After a start, mark every Session that needs continuity but holds no
/// capability as needing a rebind, so a window sees it before any turn.
pub(crate) fn seed_rebind<ResumeProof>(
    attention: &crate::continuity_attention::ContinuityAttention,
    gateway: &grapt_session::inbox::InboxGateway,
    custody: &Mutex<SessionCapabilityStore<ResumeProof>>,
) {
    // Seeding runs once at composition, before any capability is admitted.
    let held = match custody.lock() {
        Ok(custody) => custody
            .values
            .keys()
            .cloned()
            .collect::<std::collections::HashSet<_>>(),
        Err(_) => {
            crate::diagnostics::report(
                "stateengine-continuity rebind seeding skipped: capability custody lock is poisoned"
                    .to_owned(),
            );
            return;
        }
    };
    let unbound = gateway
        .snapshot_source()
        .and_then(|snapshot| {
            snapshot.project(move |inbox| {
                let sessions = inbox.continuity_bound_sessions(HELD)?;
                let store = grapt_session::SessionStore::over(inbox.store());
                sessions
                    .into_iter()
                    .filter(|session| !held.contains(session))
                    .map(|session| {
                        let record = store.record(&session)?;
                        Ok((session, record.placement))
                    })
                    .collect::<Result<Vec<(SessionId, LocationRef)>, RebindSeedError>>()
            })
        })
        .map_err(|error| error.to_string())
        .and_then(|result| result.map_err(|error| error.to_string()));
    let unbound = match unbound {
        Ok(unbound) => unbound,
        Err(error) => {
            crate::diagnostics::report(format!(
                "stateengine-continuity rebind seeding skipped: {error}"
            ));
            return;
        }
    };
    let rebind = ContinuityAttentionInfo::Degraded {
        reason: ContinuityDegradedReason::Capability,
    };
    for (session, location) in unbound {
        attention.set(&session, &location, rebind);
    }
}

/// Only this product boundary knows the StateEngine metadata keys. An absent
/// process capability for a durable binding is a rebind refusal.
pub(crate) fn call_metadata<ResumeProof, S: grapt_session::inbox::ExposedStore>(
    inbox: &grapt_session::inbox::Inbox<S>,
    custody: &SessionCapabilityStore<ResumeProof>,
    session: &SessionId,
    server: &str,
) -> Result<Option<Value>, CapabilityMetadataError> {
    if server != "stateengine" {
        return Ok(None);
    }
    let entries = InstructionService::entries(inbox.store(), session)
        .map_err(|_| CapabilityMetadataError::StoreUnreadable)?;
    let entry = entries
        .into_iter()
        .find(|entry| entry.key.as_str() == "stateengine-identity");
    let binding = entry
        .as_ref()
        .map(|entry| serde_json::from_str::<Value>(&entry.value));
    match binding {
        None => Ok(Some(json!({"stateengine.session-anonymous-v1": true}))),
        Some(Ok(value)) if value.get("scope").and_then(Value::as_str) == Some("incognito") => {
            Ok(Some(json!({"stateengine.session-anonymous-v1": true})))
        }
        Some(Ok(value))
            if value
                .get("project_id")
                .and_then(Value::as_str)
                .is_some_and(|v| !v.is_empty())
                && value
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .is_some_and(|v| !v.is_empty()) =>
        {
            let capability = custody
                .values
                .get(session)
                .ok_or(CapabilityMetadataError::RebindRequired)?;
            Ok(Some(
                json!({"stateengine.session-capability-v1": capability.expose()}),
            ))
        }
        _ => Err(CapabilityMetadataError::UnreadableBinding),
    }
}

#[cfg(test)]
mod tests {
    use super::{call_metadata, SessionCapabilityStore};

    type SessionCapabilities = SessionCapabilityStore<()>;
    use grapt_session::instruction::InstructionService;
    use grapt_types::{InstructionKey, SessionId};
    use serde_json::json;

    #[test]
    fn scc_metadata_custody_never_falls_back_after_restart_or_crosses_sessions(
    ) -> Result<(), String> {
        let store = grapt_store::EventStore::open(std::path::Path::new(":memory:"), "scc-metadata")
            .map_err(|error| error.to_string())?;
        let mut inbox =
            grapt_session::inbox::Inbox::new(store).map_err(|error| error.to_string())?;
        let session = "ses_scc_bound"
            .parse::<SessionId>()
            .map_err(|error| error.to_string())?;
        let other = "ses_scc_other"
            .parse::<SessionId>()
            .map_err(|error| error.to_string())?;
        let key = InstructionKey::new("stateengine-identity").ok_or("key")?;
        // Initialize through the instruction owner, including a removed entry.
        InstructionService::put_entry(
            inbox.store_mut(),
            &session,
            &key,
            r#"{"scope":"incognito"}"#,
            1,
        )
        .map_err(|error| error.to_string())?;
        let mut custody = SessionCapabilities::default();
        custody
            .put(session.clone(), "SCC_PRIVATE_CAPABILITY")
            .map_err(|error| error.to_string())?;
        let anonymous = Some(json!({"stateengine.session-anonymous-v1": true}));
        assert_eq!(
            call_metadata(&inbox, &custody, &session, "stateengine")
                .map_err(|error| error.to_string())?,
            anonymous
        );
        assert_eq!(
            call_metadata(&inbox, &custody, &other, "stateengine")
                .map_err(|error| error.to_string())?,
            anonymous
        );
        assert_eq!(
            call_metadata(&inbox, &custody, &session, "unrelated")
                .map_err(|error| error.to_string())?,
            None
        );
        InstructionService::put_entry(
            inbox.store_mut(),
            &session,
            &key,
            r#"{"scope":"project","project_id":"fixture","agent_id":"agt_fixture"}"#,
            2,
        )
        .map_err(|error| error.to_string())?;
        assert_eq!(
            call_metadata(&inbox, &custody, &session, "stateengine")
                .map_err(|error| error.to_string())?,
            Some(json!({"stateengine.session-capability-v1":"SCC_PRIVATE_CAPABILITY"}))
        );
        assert!(call_metadata(
            &inbox,
            &SessionCapabilities::default(),
            &session,
            "stateengine"
        )
        .is_err_and(|error| error.to_string() == "StateEngine rebind required"));
        InstructionService::put_entry(
            inbox.store_mut(),
            &session,
            &key,
            r#"{"scope":"project"}"#,
            3,
        )
        .map_err(|error| error.to_string())?;
        let error = call_metadata(&inbox, &custody, &session, "stateengine")
            .err()
            .ok_or("malformed binding passed")?
            .to_string();
        assert!(error.contains("rebind required"));
        assert!(!error.contains("SCC_PRIVATE_CAPABILITY"));
        Ok(())
    }

    #[test]
    fn capability_replacement_is_bounded_redacted_and_not_resurrected() {
        let session = "ses_context"
            .parse::<SessionId>()
            .unwrap_or_else(|error| panic!("{error}"));
        let mut custody = SessionCapabilities::default();
        custody
            .put(session.clone(), "secret-first")
            .unwrap_or_else(|error| panic!("{error}"));
        custody
            .put(session.clone(), "secret-next")
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(custody.values.len(), 1);
        assert_eq!(custody.bytes, "secret-next".len());
        assert!(!format!("{custody:?}").contains("secret-next"));
        assert!(custody.put(session.clone(), &"x".repeat(65_537)).is_err());
        assert_eq!(
            custody
                .values
                .get(&session)
                .map(|value| value.expose().as_str()),
            Some("secret-next")
        );
        drop(custody);
        assert!(SessionCapabilities::default().values.is_empty());
    }
}
