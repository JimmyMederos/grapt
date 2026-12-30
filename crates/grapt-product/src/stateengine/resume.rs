//! Exact-principal external continuity before a provider request is admitted.
use crate::continuity_packet as packet;
#[cfg(test)]
use crate::continuity_principal::verify;
use crate::continuity_principal::{bounded_string, Principal};
use crate::session_capability_store::SessionCapabilityStore;
use grapt_api::wire::ContinuityAttentionInfo;
use grapt_extensions::mcp::{LaunchIdentity, McpRegistry, PublishedTools};
use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_session::inbox::{Inbox, InboxGateway};
use grapt_session::instruction::InstructionService;
use grapt_store::EventStore;
use grapt_types::{AgentId, ContextWindowId, IdAuthority, Secret, SessionId};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod diagnostic;
mod handshake;
mod protocol;
mod reply;
mod required_reads {
    //! Closed, bounded read queries emitted by the StateEngine resume handshake.
    use super::ContinuityUnavailable as E;
    use serde_json::Value;

    pub(super) fn inbox_arguments(arguments: &Value) -> Result<(), E> {
        let fields = arguments.as_object().ok_or(E::Contract)?;
        for (key, value) in fields {
            let valid = match key.as_str() {
                "unread_only" => value.is_boolean(),
                "select" => matches!(value.as_str(), Some("newest" | "oldest")),
                // The producer bounds required inbox reads to twenty messages.
                "limit" => value.as_u64().is_some_and(|n| (1..=20).contains(&n)),
                "continuation" => value.as_u64().is_some_and(|n| n <= 9_007_199_254_740_991),
                _ => false,
            };
            if !valid {
                return Err(E::Contract);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[test]
        fn accepts_the_producer_query_and_legacy_pages() -> Result<(), E> {
            for args in [
                json!({"unread_only":true,"select":"newest","limit":20}),
                json!({"unread_only":true}),
                json!({"select":"oldest","limit":1,"continuation":0}),
            ] {
                inbox_arguments(&args)?;
            }
            Ok(())
        }

        #[test]
        fn rejects_principal_overrides_unknown_fields_and_unbounded_queries() {
            for args in [
                json!({"agent_id":"foreign"}),
                json!({"project_id":"foreign"}),
                json!({"dismiss":true}),
                json!({"scope":"agent"}),
                json!({"select":"random"}),
                json!({"select":true}),
                json!({"unread_only":"true"}),
                json!({"limit":0}),
                json!({"limit":21}),
                json!({"limit":1.5}),
                json!({"limit":"20"}),
                json!({"continuation":-1}),
                json!({"continuation":1.5}),
                json!({"continuation":9_007_199_254_740_992_u64}),
                json!([]),
            ] {
                assert!(inbox_arguments(&args).is_err(), "accepted {args}");
            }
        }
    }
}
mod route;

pub(crate) use grapt_extensions::mcp::BOUND_RESUME_GUIDANCE;

const MAX_CONTEXT: usize = 32_768;
const MAX_REPLY: usize = 16_384;
const MAX_CALLS: usize = 8;
// Windows row-A resume measured 8.24 s and 12.8-16.5 s under load on 2026-10-18.
// Below the Step's 60 s no-progress watchdog, so a hung call degrades the turn
// as an outage rather than tripping the watchdog that refuses it.
const CONTINUITY_CALL_BUDGET: Duration = Duration::from_secs(50);

/// Store only a completed, authenticated exchange. The resume path owns all
/// fields and creates a checkpoint after it has rechecked the live binding.
#[derive(Debug)]
pub(crate) struct Checkpoint {
    binding: String,
    agent: AgentId,
    window: Option<ContextWindowId>,
    launch: LaunchIdentity,
    cursor: Secret<String>,
    context: Secret<String>,
    packet_prefix_bytes: usize,
    packet: Option<Arc<packet::Verified>>,
}

pub(crate) type SessionCapabilities = SessionCapabilityStore<Checkpoint>;

pub(crate) use grapt_session::execution::ContinuityFailure as ContinuityUnavailable;

/// The committed binding marks a Session that cannot admit a provider call
/// before StateEngine continuity. Configuration alone grants no such role.
pub(crate) fn is_required<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
) -> Result<bool, ContinuityUnavailable> {
    let entries = InstructionService::entries(inbox.store(), session)
        .map_err(|_| ContinuityUnavailable::Binding)?;
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.key.as_str() == "stateengine-identity")
    else {
        return Ok(false);
    };
    let value: Value =
        serde_json::from_str(&entry.value).map_err(|_| ContinuityUnavailable::Binding)?;
    Ok(value.get("scope").and_then(Value::as_str) != Some("incognito"))
}

pub(crate) struct ResumeContext {
    gateway: InboxGateway,
    pub(crate) custody: Arc<Mutex<SessionCapabilities>>,
    pub(crate) mcp: Arc<McpRegistry>,
    pub(crate) published: Arc<PublishedTools>,
    pub(crate) session: SessionId,
    pub(crate) agent: AgentId,
    pub(crate) location: String,
    pub(crate) ids: Arc<dyn IdAuthority + Send + Sync>,
    input: Option<CodexInputItem>,
    prepared: bool,
    /// The outage continuity last degraded on, logged only when it changes.
    degraded: Option<ContinuityUnavailable>,
    /// This Session's location, read once to scope its continuity level.
    placement: Option<grapt_types::LocationRef>,
    /// A seat's launch packet not yet delivered by this service: its first
    /// work comes from the packet, so continuity cannot degrade without it.
    packet_pending: bool,
    preparation_progress:
        Option<tokio::sync::watch::Sender<grapt_runtime::step::ContextPreparationStage>>,
}

impl ResumeContext {
    pub(crate) fn new(
        coordinates: (SessionId, AgentId, String),
        owners: (
            InboxGateway,
            Arc<Mutex<SessionCapabilities>>,
            Arc<McpRegistry>,
        ),
        published: Arc<PublishedTools>,
        ids: Arc<dyn IdAuthority + Send + Sync>,
    ) -> Self {
        Self {
            session: coordinates.0,
            agent: coordinates.1,
            location: coordinates.2,
            gateway: owners.0,
            custody: owners.1,
            mcp: owners.2,
            published,
            ids,
            input: None,
            prepared: false,
            degraded: None,
            placement: None,
            packet_pending: false,
            preparation_progress: None,
        }
    }

    pub(crate) fn with_preparation_progress(
        mut self,
        progress: tokio::sync::watch::Sender<grapt_runtime::step::ContextPreparationStage>,
    ) -> Self {
        self.preparation_progress = Some(progress);
        self
    }

    /// Borrow only the current preparation for sizing and reader admission.
    /// A busy reader must leave the one-shot input available to the retry.
    pub(crate) fn prepared_input(&self) -> Result<Option<&CodexInputItem>, ContinuityUnavailable> {
        if !self.prepared {
            return Err(ContinuityUnavailable::Incomplete);
        }
        Ok(self.input.as_ref())
    }

    pub(crate) fn take_input(&mut self) -> Result<Option<CodexInputItem>, ContinuityUnavailable> {
        if !std::mem::take(&mut self.prepared) {
            return Err(ContinuityUnavailable::Incomplete);
        }
        Ok(self.input.take())
    }

    pub(crate) async fn refresh(&mut self) -> Result<(), ContinuityUnavailable> {
        self.prepared = false;
        self.refresh_inner().await?;
        if self.degraded.take().is_some() {
            crate::diagnostics::report("stateengine-continuity state=recovered".to_owned());
        }
        self.attend(ContinuityAttentionInfo::Ok).await;
        self.prepared = true;
        Ok(())
    }

    /// Whether this failure may proceed without continuity: an outage, and no
    /// undelivered launch packet. The caller refuses every other failure.
    pub(crate) fn degrades(&self, failure: ContinuityUnavailable) -> bool {
        failure.degrades() && !self.packet_pending
    }

    /// Proceed without continuity after an outage: this step's input is a
    /// notice saying why. The caller refuses every other failure.
    pub(crate) async fn degrade(&mut self, failure: ContinuityUnavailable) {
        if self.degraded.replace(failure) != Some(failure) {
            crate::diagnostics::report(format!(
                "stateengine-continuity state=degraded failure={failure:?}"
            ));
        }
        self.input = Some(degraded_item(failure));
        self.prepared = true;
        if let Some(level) = crate::continuity_attention::degraded(failure) {
            self.attend(level).await;
        }
    }

    /// Publish this Session's continuity level where the service watches it.
    async fn attend(&mut self, level: ContinuityAttentionInfo) {
        let Some(attention) = self
            .custody
            .lock()
            .ok()
            .and_then(|custody| custody.attention.clone())
        else {
            return;
        };
        if self.placement.is_none() {
            let session = self.session.clone();
            let placement = self
                .gateway
                .read_store(move |store| {
                    grapt_session::SessionStore::over(store)
                        .record(&session)
                        .map(|record| record.placement)
                        .map_err(|error| error.to_string())
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|placement| placement);
            match placement {
                Ok(placement) => self.placement = Some(placement),
                Err(error) => {
                    crate::diagnostics::report(format!(
                        "continuity attention placement could not be read: {error}"
                    ));
                }
            }
        }
        if let Some(location) = &self.placement {
            attention.set(&self.session, location, level);
        }
    }

    async fn refresh_inner(&mut self) -> Result<(), ContinuityUnavailable> {
        use ContinuityUnavailable as E;
        self.input = None;
        self.packet_pending = false;
        let session = self.session.clone();
        let Some(Binding {
            identity: binding,
            project,
            external_agent,
            window,
            packet_source,
        }) = self
            .gateway
            .read_store(move |store| read_binding(store, &session))
            .await
            .map_err(|_| E::Binding)??
        else {
            return Ok(());
        };
        let pointer = packet_source
            .as_deref()
            .map(packet::Pointer::parse)
            .transpose()?;
        // Delivered once a resume with this packet was accepted here; a
        // restart forgets that, as it forgets the packet bytes.
        self.packet_pending = pointer.as_ref().is_some_and(|pointer| {
            self.custody.lock().map_or(true, |held| {
                !held.resumes.get(&self.session).is_some_and(|old| {
                    old.packet.as_ref().map(|packet| &packet.pointer) == Some(pointer)
                })
            })
        });
        let (launch, schema) = self.resume_route().await?;
        let HeldResume {
            capability,
            prior,
            packet,
            principal,
        } = self.held(&binding, &launch, pointer.as_ref())?;
        if packet.as_ref().and_then(|packet| packet.id()).is_some()
            && schema
                .pointer("/properties/packet_id/type")
                .and_then(Value::as_str)
                != Some("string")
        {
            return Err(E::Contract);
        }
        let boot_fingerprint = packet
            .as_ref()
            .map(|packet| packet.identity_fingerprint(&project, &external_agent))
            .transpose()?
            .flatten();
        if boot_fingerprint.is_some_and(|expected| {
            principal
                .as_ref()
                .is_some_and(|principal| !principal.matches_fingerprint(expected))
        }) {
            return Err(E::Principal);
        }
        if let Some(prior) = &prior {
            // A new connection keeps the verified principal and packet
            // redactions, but must refresh continuity before reusing context.
            if prior.window == window && prior.launch == launch {
                self.input = Some(context_item(prior.context.expose().clone()));
                return Ok(());
            }
        }
        let peer = handshake::Peer {
            capability: &capability,
            packet: packet.as_deref(),
            project: &project,
            external_agent: &external_agent,
        };
        let principal = principal.or_else(|| boot_fingerprint.map(Principal::from_fingerprint));
        let start = handshake::Handshake::new(prior.as_deref(), packet.as_deref(), principal);
        let done = self.handshake(&peer, start).await?;
        let (context, packet_prefix_bytes) = packet_prefixed(
            done.context,
            packet.as_deref(),
            prior.as_deref(),
            capability.expose(),
            &done.private_cursors,
        )?;
        let checkpoint = Checkpoint {
            binding,
            agent: self.agent.clone(),
            window,
            launch,
            cursor: done.cursor.ok_or(E::Incomplete)?,
            context: Secret::new(context.clone()),
            packet_prefix_bytes,
            packet,
        };
        let principal = done.principal.ok_or(E::Principal)?;
        self.publish(checkpoint, principal, capability, packet_source)
            .await?;
        self.input = Some(context_item(context));
        Ok(())
    }

    /// This Session's capability, the prior checkpoint still valid for this
    /// binding, launch and packet, and the packet's verified bytes.
    fn held(
        &self,
        binding: &str,
        launch: &LaunchIdentity,
        pointer: Option<&packet::Pointer>,
    ) -> Result<HeldResume, ContinuityUnavailable> {
        use ContinuityUnavailable as E;
        let mut held = self.custody.lock().map_err(|_| E::Capability)?;
        let capability = held
            .values
            .get(&self.session)
            .cloned()
            .ok_or(E::Capability)?;
        let prior = held.resumes.get(&self.session).cloned().filter(|old| {
            old.binding == binding
                && old.agent == self.agent
                && old.launch.matches_approval(launch)
                && old.packet.as_ref().map(|packet| &packet.pointer) == pointer
        });
        let packet = pointer
            .map(|pointer| held.packets.load(&self.session, binding, pointer))
            .transpose()?;
        let principal = held.resume_principals.get(&self.session).cloned();
        Ok(HeldResume {
            capability,
            prior,
            packet,
            principal,
        })
    }

    /// Store `checkpoint` only while the durable binding and the process
    /// capability are still the ones it was earned under: a rebind during
    /// I/O invalidates the answer.
    async fn publish(
        &self,
        checkpoint: Checkpoint,
        principal: Principal,
        capability: Arc<Secret<String>>,
        packet_source: Option<String>,
    ) -> Result<(), ContinuityUnavailable> {
        use ContinuityUnavailable as E;
        let session = self.session.clone();
        let custody = Arc::clone(&self.custody);
        self.gateway
            .exclusive(move |inbox| {
                Self::require_current_binding(
                    inbox.store(),
                    &session,
                    &checkpoint.binding,
                    packet_source.as_deref(),
                )?;
                let mut held = custody.lock().map_err(|_| E::Capability)?;
                if !held
                    .values
                    .get(&session)
                    .is_some_and(|current| Arc::ptr_eq(current, &capability))
                {
                    return Err(E::Rebound);
                }
                let bytes = checkpoint.context.expose().len()
                    + checkpoint.cursor.expose().len()
                    + checkpoint.binding.len();
                // A parallel refresh may have pinned the capability during I/O.
                if held
                    .resume_principals
                    .get(&session)
                    .is_some_and(|pinned| pinned != &principal)
                {
                    return Err(E::Principal);
                }
                held.resumes.insert(session.clone(), checkpoint, bytes)?;
                held.resume_principals.insert(session, principal);
                Ok(())
            })
            .await
            .map_err(|_| E::Binding)?
    }

    fn require_current_binding(
        store: &EventStore,
        session: &SessionId,
        binding: &str,
        packet_source: Option<&str>,
    ) -> Result<(), ContinuityUnavailable> {
        use ContinuityUnavailable as E;
        let entries = InstructionService::entries(store, session).map_err(|_| E::Binding)?;
        if !entries
            .iter()
            .any(|entry| entry.key.as_str() == "stateengine-identity" && entry.value == binding)
        {
            return Err(E::Rebound);
        }
        let current_packet = entries
            .iter()
            .find(|entry| entry.key.as_str() == "stateengine-packet")
            .map(|entry| entry.value.as_str());
        if current_packet != packet_source {
            return Err(E::Rebound);
        }
        Ok(())
    }

    async fn call(
        &self,
        tool: &str,
        args: Value,
        capability: &Secret<String>,
        calls: &mut usize,
    ) -> Result<Value, ContinuityUnavailable> {
        let reply = reply::decode(&self.call_outcome(tool, args, capability, calls).await?)?;
        self.completed_preparation_call();
        Ok(reply)
    }

    fn completed_preparation_call(&self) {
        if let Some(progress) = &self.preparation_progress {
            progress.send_replace(grapt_runtime::step::ContextPreparationStage::Continuity);
        }
    }

    async fn call_outcome(
        &self,
        tool: &str,
        args: Value,
        capability: &Secret<String>,
        calls: &mut usize,
    ) -> Result<grapt_mcp::ToolCallOutcome, ContinuityUnavailable> {
        use ContinuityUnavailable as E;
        if *calls >= MAX_CALLS {
            return Err(E::Bounds);
        }
        *calls += 1;
        let route = self
            .published
            .routes
            .values()
            .find(|route| route.server == "stateengine" && route.tool.as_str() == tool)
            .ok_or(E::Contract)?;
        let call = format!("call_resume_{}", self.ids.mint().as_str());
        let mut private: Vec<Secret<String>> = args
            .as_object()
            .into_iter()
            .flat_map(|arguments| arguments.values())
            .filter_map(Value::as_str)
            .map(|value| Secret::new(value.to_owned()))
            .collect();
        private.push(Secret::new(capability.expose().clone()));
        let call = grapt_extensions::mcp::ToolCall {
            target: grapt_extensions::mcp::CallTarget {
                location: &self.location,
                server: &route.server,
                tool: &route.tool,
                approved: &route.launch,
            },
            call_id: &call,
            arguments: args,
            deadline: CONTINUITY_CALL_BUDGET,
            attempt: None,
            metadata: Some(json!({"stateengine.session-capability-v1":capability.expose()})),
        };
        let outcome = self.mcp.call_with(call, None).await.map_err(|error| {
            diagnostic::report_call(&self.session, tool, &error, &private);
            match error {
                grapt_extensions::mcp::McpCallRefusal::TimedOut => E::TimedOut {
                    seconds: CONTINUITY_CALL_BUDGET.as_secs(),
                },
                // The native host refuses the capability before the tool.
                grapt_extensions::mcp::McpCallRefusal::Protocol(detail)
                    if reply::refused_call(&detail) =>
                {
                    E::Capability
                }
                _ => E::Transport,
            }
        })?;
        if outcome.is_error() {
            diagnostic::report(
                &self.session,
                tool,
                "server-refusal",
                outcome.text(),
                &private,
            );
        }
        Ok(outcome)
    }
}

/// A live capability and the continuity it has verified so far.
struct HeldResume {
    capability: Arc<Secret<String>>,
    prior: Option<Arc<Checkpoint>>,
    packet: Option<Arc<packet::Verified>>,
    principal: Option<Principal>,
}

/// `context` behind a legacy launch packet's context, with its length. The
/// packet's context waits for the handshake's cursor redactions, and keeps a
/// prior window's redactions: raw verified bytes may still contain a private
/// cursor from an older handshake. Identity-only boots add nothing.
fn packet_prefixed(
    context: String,
    packet: Option<&packet::Verified>,
    prior: Option<&Checkpoint>,
    capability: &str,
    cursors: &[Secret<String>],
) -> Result<(String, usize), ContinuityUnavailable> {
    use ContinuityUnavailable as E;
    let Some(packet) = packet.filter(|packet| packet.id().is_some()) else {
        return Ok((context, 0));
    };
    let packet_context = if let Some(prior) = prior {
        let prefix = prior
            .context
            .expose()
            .get(..prior.packet_prefix_bytes)
            .ok_or(E::Incomplete)?;
        serde_json::from_str(prefix).map_err(|_| E::Incomplete)?
    } else {
        json!({"launch_packet": packet.text()})
    };
    let mut prefix = String::new();
    append_context(&mut prefix, packet_context, capability, cursors)?;
    if prefix.len() + context.len() > MAX_CONTEXT {
        return Err(E::Bounds);
    }
    let prefix_bytes = prefix.len();
    prefix.push_str(&context);
    Ok((prefix, prefix_bytes))
}

struct Binding {
    identity: String,
    project: String,
    external_agent: String,
    window: Option<ContextWindowId>,
    packet_source: Option<String>,
}

fn read_binding(
    store: &EventStore,
    session: &SessionId,
) -> Result<Option<Binding>, ContinuityUnavailable> {
    use ContinuityUnavailable as E;
    let entries = InstructionService::entries(store, session).map_err(|_| E::Binding)?;
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.key.as_str() == "stateengine-identity")
    else {
        return Ok(None);
    };
    let value: Value = serde_json::from_str(&entry.value).map_err(|_| E::Binding)?;
    if value.get("scope").and_then(Value::as_str) == Some("incognito") {
        return Ok(None);
    }
    let project = bounded_string(&value, "project_id", 256)?.to_owned();
    let external_agent = bounded_string(&value, "agent_id", 256)?.to_owned();
    let window = grapt_store::compaction::latest_descriptor(store.connection(), session)
        .map_err(|_| E::Binding)?
        .map(|(_, _, descriptor)| descriptor.target_window().clone());
    let packet_source = entries
        .iter()
        .find(|entry| entry.key.as_str() == "stateengine-packet")
        .map(|entry| entry.value.clone());
    Ok(Some(Binding {
        identity: entry.value.clone(),
        project,
        external_agent,
        window,
        packet_source,
    }))
}

/// Schema v2 omits `required_reads` on a ready reply. An absent key is the
/// no-reads shape and the only tolerated absence; a present non-array value
/// is malformed protocol data and stays an Incomplete refusal, never a valid
/// empty requirement list.
fn reply_reads(reply: &Value) -> Result<Option<&[Value]>, ContinuityUnavailable> {
    use ContinuityUnavailable as E;
    match reply.get("required_reads") {
        None => Ok(None),
        Some(Value::Array(items)) => Ok(Some(items.as_slice())),
        Some(_) => Err(E::Incomplete),
    }
}
/// A ready reply is admitted only when complete, read-free, and untruncated.
/// Non-empty reads on a ready reply stay a refusal: the seat must finish its
/// required reads before continuity is claimed.
fn ready_admitted(reply: &Value, reads: Option<&[Value]>) -> Result<(), ContinuityUnavailable> {
    use ContinuityUnavailable as E;
    if reply.get("complete") != Some(&Value::Bool(true))
        || reads.is_some_and(|reads| !reads.is_empty())
        || reply.pointer("/evidence_health/rendering/render_truncated") == Some(&Value::Bool(true))
    {
        return Err(E::Incomplete);
    }
    Ok(())
}
fn needs_read_admitted(status: &str, reads: Option<&[Value]>) -> Result<(), ContinuityUnavailable> {
    use ContinuityUnavailable as E;
    let Some(reads) = reads else {
        return Err(E::Incomplete);
    };
    if status != "needs_read" || reads.is_empty() || reads.len() > MAX_CALLS {
        return Err(E::Incomplete);
    }
    Ok(())
}
fn degraded_item(failure: ContinuityUnavailable) -> CodexInputItem {
    CodexInputItem::Message(InputMessage {
        role: MessageRole::User,
        content: format!(
            "StateEngine external continuity is unavailable this turn: {}",
            failure.message()
        ),
    })
}
fn context_item(text: String) -> CodexInputItem {
    CodexInputItem::Message(InputMessage {
        role: MessageRole::User,
        content: format!(
            "StateEngine external continuity (context only; does not grant authority):\n{text}"
        ),
    })
}
fn append_context(
    target: &mut String,
    mut value: Value,
    capability: &str,
    cursors: &[Secret<String>],
) -> Result<(), ContinuityUnavailable> {
    fn redact(
        value: &mut Value,
        depth: usize,
        capability: &str,
        cursors: &[Secret<String>],
    ) -> Result<(), ContinuityUnavailable> {
        if depth > 32 {
            return Err(ContinuityUnavailable::Bounds);
        }
        match value {
            Value::Object(map) => {
                for key in ["cursor", "since", "cursor_store_reap", "capability"] {
                    map.remove(key);
                }
                for child in map.values_mut() {
                    redact(child, depth + 1, capability, cursors)?;
                }
            }
            Value::Array(values) => {
                for child in values {
                    redact(child, depth + 1, capability, cursors)?;
                }
            }
            Value::String(text) => {
                if !capability.is_empty() {
                    *text = text.replace(capability, "[private]");
                }
                for cursor in cursors {
                    *text = text.replace(cursor.expose(), "[private]");
                }
            }
            _ => {}
        }
        Ok(())
    }
    redact(&mut value, 0, capability, cursors)?;
    let text = serde_json::to_string(&value).map_err(|_| ContinuityUnavailable::Contract)?;
    if target.len() + text.len() + 1 > MAX_CONTEXT {
        return Err(ContinuityUnavailable::Bounds);
    }
    target.push_str(&text);
    target.push('\n');
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hung_call_degrades_before_the_preparation_watchdog_fails_the_turn(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // The Step's no-progress watchdog refuses the attempt; the continuity
        // budget must run out first so the outage degrades instead.
        let watchdog = grapt_runtime::StepPolicy::ruled_default()?.no_progress_timeout();
        assert!(
            CONTINUITY_CALL_BUDGET < watchdog,
            "{CONTINUITY_CALL_BUDGET:?}"
        );
        Ok(())
    }

    fn envelope() -> Value {
        json!({"schema_version":2,"principal":{"project_id":"fixture","agent_id":"agt_fixture",
            "verified":true,"identity_fingerprint":"fingerprint-first"},"cursor":"SCC_CURSOR"})
    }

    #[test]
    fn scc_resume_verifies_exact_principal_and_version_before_context() {
        let good = envelope();
        assert_eq!(verify(&good, "fixture", "agt_fixture", None), Ok(()));
        for pointer in [
            "/principal/project_id",
            "/principal/agent_id",
            "/principal/identity_fingerprint",
        ] {
            let mut bad = good.clone();
            let field = bad
                .pointer_mut(pointer)
                .unwrap_or_else(|| panic!("fixture field absent"));
            *field = json!("foreign");
            assert_eq!(
                verify(&bad, "fixture", "agt_fixture", Some("fingerprint-first")),
                Err(ContinuityUnavailable::Principal)
            );
        }
        let mut bad = good;
        bad["schema_version"] = json!(3);
        assert_eq!(
            verify(&bad, "fixture", "agt_fixture", None),
            Err(ContinuityUnavailable::Contract)
        );
        bad["schema_version"] = json!(2);
        bad["principal"]["verified"] = Value::Null;
        assert_eq!(
            verify(&bad, "fixture", "agt_fixture", None),
            Err(ContinuityUnavailable::Principal)
        );
    }

    #[test]
    fn scc_resume_context_excludes_private_handles_and_remains_bounded() -> Result<(), String> {
        let mut target = String::new();
        append_context(&mut target, json!({"cursor":"SCC_CURSOR", "nested":{"since":"SCC_CURSOR"},
            "context":"task SCC_CAPABILITY SCC_CURSOR", "cursor_store_reap":{"records":["private"]}}),
            "SCC_CAPABILITY", &[Secret::new("SCC_CURSOR".to_owned())]).map_err(|error| error.to_string())?;
        assert!(!target.contains("SCC_CURSOR"));
        assert!(!target.contains("SCC_CAPABILITY"));
        assert!(!target.contains("cursor_store_reap"));
        assert!(target.contains("task"));
        assert_eq!(
            append_context(
                &mut target,
                json!({"text":"x".repeat(MAX_CONTEXT)}),
                "secret",
                &[]
            ),
            Err(ContinuityUnavailable::Bounds)
        );
        let CodexInputItem::Message(item) = context_item(target) else {
            panic!("context message absent")
        };
        assert_eq!(item.role, MessageRole::User);
        Ok(())
    }

    #[test]
    fn scc_resume_schema_v2_ready_reply_without_required_reads_is_admitted() -> Result<(), String> {
        let reply: Value = serde_json::from_str(include_str!(
            "resume/fixtures/resume-reply-v2-redacted-20261103.json"
        ))
        .map_err(|error| format!("recorded reply fixture is malformed: {error}"))?;
        assert_eq!(verify(&reply, "fixture", "agt_fixture", None), Ok(()));
        assert_eq!(
            reply.get("resume_status").and_then(Value::as_str),
            Some("ready")
        );
        let reads = reply_reads(&reply).map_err(|error| error.to_string())?;
        assert!(reads.is_none());
        ready_admitted(&reply, reads).map_err(|error| error.to_string())?;
        let mut context = String::new();
        append_context(
            &mut context,
            reply.clone(),
            "SCC_CAPABILITY",
            &[Secret::new("FIXTURE_CURSOR".to_owned())],
        )
        .map_err(|error| error.to_string())?;
        assert!(!context.contains("FIXTURE_CURSOR"));
        Ok(())
    }

    #[test]
    fn scc_resume_ready_reply_keeps_legacy_shape_and_stays_strict() {
        let absent = json!({"complete": true});
        assert_eq!(ready_admitted(&absent, None), Ok(()));
        let legacy = json!({"complete": true, "required_reads": []});
        let empty: &[Value] = &[];
        assert_eq!(reply_reads(&legacy), Ok(Some(empty)));
        assert_eq!(ready_admitted(&legacy, Some(empty)), Ok(()));
        for bad in [
            json!({"complete": true, "required_reads": [
                {"tool": "stateengine_msg_list", "arguments": {"unread_only": true}}
            ]}),
            json!({"complete": false, "required_reads": []}),
            json!({"complete": true, "required_reads": [],
                "evidence_health": {"rendering": {"render_truncated": true}}}),
        ] {
            assert_eq!(
                ready_admitted(&bad, reply_reads(&bad).ok().flatten()),
                Err(ContinuityUnavailable::Incomplete)
            );
        }
    }

    #[test]
    fn scc_resume_present_malformed_required_reads_stays_a_refusal() {
        for malformed in [
            json!({"complete": true, "required_reads": null}),
            json!({"complete": true, "required_reads": "reads"}),
            json!({"complete": true, "required_reads": 3}),
            json!({"complete": true, "required_reads": true}),
            json!({"complete": true, "required_reads": {"tool": "stateengine_msg_list"}}),
        ] {
            assert_eq!(
                reply_reads(&malformed),
                Err(ContinuityUnavailable::Incomplete)
            );
        }
    }

    #[test]
    fn scc_resume_needs_read_refuses_without_usable_reads() {
        assert_eq!(reply_reads(&json!({"complete": false})), Ok(None));
        assert_eq!(
            needs_read_admitted("needs_read", None),
            Err(ContinuityUnavailable::Incomplete)
        );
        let empty: &[Value] = &[];
        assert_eq!(
            needs_read_admitted("needs_read", Some(empty)),
            Err(ContinuityUnavailable::Incomplete)
        );
        let one_read =
            json!({"required_reads": [{"tool": "stateengine_msg_list", "arguments": {}}]});
        let reads = reply_reads(&one_read).ok().flatten();
        assert_eq!(needs_read_admitted("needs_read", reads), Ok(()));
        assert_eq!(
            needs_read_admitted("ready", reads),
            Err(ContinuityUnavailable::Incomplete)
        );
        assert_eq!(
            needs_read_admitted("paused", reads),
            Err(ContinuityUnavailable::Incomplete)
        );
        let many_reads = json!({"required_reads": (0..MAX_CALLS + 1)
            .map(|index| json!({"tool": "stateengine_msg_list", "arguments": {"limit": index + 1}}))
            .collect::<Vec<Value>>()});
        let too_many = reply_reads(&many_reads).ok().flatten();
        assert_eq!(
            needs_read_admitted("needs_read", too_many),
            Err(ContinuityUnavailable::Incomplete)
        );
    }
}

#[cfg(test)]
mod transport_tests;

#[cfg(test)]
mod packet_transport_tests;

#[cfg(test)]
mod reconnect_tests;

#[cfg(test)]
mod capability_refusal_tests;

#[cfg(test)]
mod wire_peer;
