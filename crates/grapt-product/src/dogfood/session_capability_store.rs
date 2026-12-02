//! Bounded custody for process-private StateEngine capabilities.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use grapt_api::u3a::{ContinuityAttentionInfo, ContinuityDegradedReason};

use grapt_instruction::InstructionService;
use grapt_runtime::mailbox::remote::credential::ProvisionGeneration;
use grapt_types::{LocationRef, Secret, SessionId};
use serde_json::{json, Value};

use super::continuity_attention::HELD;

#[derive(Debug)]
pub(in crate::dogfood) struct SessionCapabilityStore<ResumeProof> {
    pub(in crate::dogfood) values: BTreeMap<SessionId, Arc<Secret<String>>>,
    /// Resource ownership only, bounded by the same 128 capability Sessions.
    /// Replacing a binding invalidates even tokens held by an older refresh.
    pub(in crate::dogfood) producer_bindings:
        BTreeMap<SessionId, Arc<std::sync::atomic::AtomicBool>>,
    pub(in crate::dogfood) native_principals: BTreeMap<SessionId, grapt_api::SealedPrincipal>,
    pub(in crate::dogfood) resumes: BTreeMap<SessionId, Arc<ResumeProof>>,
    pub(in crate::dogfood) packets: super::continuity_packet::Cache,
    /// The authenticated provision each held capability came from, bounded by
    /// the same Sessions; minted process-wide, so a generation never repeats.
    pub(in crate::dogfood) generations: BTreeMap<SessionId, ProvisionGeneration>,
    minted: Option<ProvisionGeneration>,
    /// Where each Session's continuity level is published.
    pub(in crate::dogfood) attention: Option<Arc<super::continuity_attention::ContinuityAttention>>,
    bytes: usize,
}

impl<ResumeProof> Default for SessionCapabilityStore<ResumeProof> {
    fn default() -> Self {
        Self {
            values: BTreeMap::new(),
            producer_bindings: BTreeMap::new(),
            native_principals: BTreeMap::new(),
            resumes: BTreeMap::new(),
            packets: Default::default(),
            generations: BTreeMap::new(),
            minted: None,
            attention: None,
            bytes: 0,
        }
    }
}

impl<ResumeProof> SessionCapabilityStore<ResumeProof> {
    pub(super) fn check_put(&self, session: &SessionId, capability: &str) -> Result<usize, String> {
        if capability.len() > 65_536 {
            return Err("StateEngine capability exceeds 64 KiB".to_owned());
        }
        let prior = self.values.get(session);
        if prior.is_none() && self.values.len() >= 128 {
            return Err("StateEngine capability session bound reached".to_owned());
        }
        let bytes = self.bytes - prior.map_or(0, |value| value.expose().len()) + capability.len();
        if bytes > 1_048_576 {
            return Err("StateEngine capability aggregate byte bound reached".to_owned());
        }
        Ok(bytes)
    }
    pub(in crate::dogfood) fn put(
        &mut self,
        session: SessionId,
        capability: &str,
    ) -> Result<(), String> {
        let bytes = self.check_put(&session, capability)?;
        // Checked before any custody changes: an exhausted counter refuses.
        let generation = match self.minted {
            None => ProvisionGeneration::FIRST,
            Some(minted) => minted
                .next()
                .ok_or_else(|| "StateEngine capability generation is exhausted".to_owned())?,
        };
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
        self.generations.insert(session.clone(), generation);
        self.minted = Some(generation);
        self.native_principals.remove(&session);
        self.bytes = bytes;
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
        self.generations.remove(session);
        self.native_principals.remove(session);
        self.resumes.remove(session);
        self.packets.remove(session);
    }
}

/// After a start, mark every Session that needs continuity but holds no
/// capability as needing a rebind, so a window sees it before any turn.
pub(in crate::dogfood) fn seed_rebind<ResumeProof>(
    attention: &super::continuity_attention::ContinuityAttention,
    inbox: &Arc<Mutex<grapt_inbox::Inbox>>,
    custody: &Mutex<SessionCapabilityStore<ResumeProof>>,
) {
    seed_rebind_gateway(
        attention,
        &grapt_inbox::InboxGateway::shared(Arc::clone(inbox)),
        custody,
    );
}

pub(in crate::dogfood) fn seed_rebind_gateway<ResumeProof>(
    attention: &super::continuity_attention::ContinuityAttention,
    gateway: &grapt_inbox::InboxGateway,
    custody: &Mutex<SessionCapabilityStore<ResumeProof>>,
) {
    let unbound = gateway
        .snapshot_source()
        .and_then(|snapshot| {
            snapshot.project(|inbox| {
                let custody = custody
                    .lock()
                    .map_err(|_| "capability custody lock is poisoned".to_owned())?;
                let sessions = inbox
                    .continuity_bound_sessions(HELD)
                    .map_err(|error| error.to_string())?;
                let store = grapt_session::SessionStore::over(inbox.store());
                sessions
                    .into_iter()
                    .filter(|session| !custody.values.contains_key(session))
                    .map(|session| {
                        let record = store.record(&session).map_err(|error| error.to_string())?;
                        Ok((session, record.placement))
                    })
                    .collect::<Result<Vec<(SessionId, LocationRef)>, String>>()
            })
        })
        .map_err(|error| error.to_string())
        .and_then(|result| result);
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
pub(in crate::dogfood) fn call_metadata<ResumeProof, S: grapt_inbox::ExposedStore>(
    inbox: &grapt_inbox::Inbox<S>,
    custody: &SessionCapabilityStore<ResumeProof>,
    session: &SessionId,
    server: &str,
) -> Result<Option<Value>, String> {
    if server != "stateengine" {
        return Ok(None);
    }
    let entries = InstructionService::entries(inbox.store(), session)
        .map_err(|_| "StateEngine binding could not be read".to_owned())?;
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
                .ok_or_else(|| "StateEngine rebind required".to_owned())?;
            Ok(Some(
                json!({"stateengine.session-capability-v1": capability.expose()}),
            ))
        }
        _ => Err("StateEngine binding is unreadable; rebind required".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::{call_metadata, SessionCapabilityStore};

    type SessionCapabilities = SessionCapabilityStore<()>;
    use grapt_instruction::InstructionService;
    use grapt_types::{InstructionKey, SessionId};
    use serde_json::json;

    #[test]
    fn scc_metadata_custody_never_falls_back_after_restart_or_crosses_sessions(
    ) -> Result<(), String> {
        let store = grapt_store::EventStore::open(std::path::Path::new(":memory:"), "scc-metadata")
            .map_err(|error| error.to_string())?;
        let mut inbox = grapt_inbox::Inbox::new(store).map_err(|error| error.to_string())?;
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
        custody.put(session.clone(), "SCC_PRIVATE_CAPABILITY")?;
        let anonymous = Some(json!({"stateengine.session-anonymous-v1": true}));
        assert_eq!(
            call_metadata(&inbox, &custody, &session, "stateengine")?,
            anonymous
        );
        assert_eq!(
            call_metadata(&inbox, &custody, &other, "stateengine")?,
            anonymous
        );
        assert_eq!(
            call_metadata(&inbox, &custody, &session, "unrelated")?,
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
            call_metadata(&inbox, &custody, &session, "stateengine")?,
            Some(json!({"stateengine.session-capability-v1":"SCC_PRIVATE_CAPABILITY"}))
        );
        assert!(call_metadata(
            &inbox,
            &SessionCapabilities::default(),
            &session,
            "stateengine"
        )
        .is_err_and(|error| error == "StateEngine rebind required"));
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
            .ok_or("malformed binding passed")?;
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
