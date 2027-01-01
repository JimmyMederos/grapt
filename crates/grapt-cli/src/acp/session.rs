//! Connection-local attachments over durable product sessions.

use std::{future::Future, path::Path, sync::Arc};

use grapt_types::{SessionId, SessionMode};
use serde_json::{json, Value};

use super::catalog::{Catalog, ModelRef};
use super::session_params::{
    cwd, mcp_servers, nullable_string, object, record, required_string, same_durable_cwd,
    session_cwd,
};
use super::session_state::{AttachedSession, McpRegistration};
use super::window::Lease;
use super::{AcpService, RpcFault};
use grapt_client::api::route;
use grapt_client::contract::{Operation, SessionOperation};

impl AcpService {
    pub(crate) async fn new_session(&self, params: Value) -> Result<Value, RpcFault> {
        let cwd = cwd(&params)?;
        let mcp = mcp_servers(&params, true)?;
        let catalog = Catalog::load(self.client(), &cwd).await?;
        let response = self
            .client()
            .send_wire::<Value>(
                &route::json(
                    session_route(SessionOperation::Create, None)?,
                    &json!({
                        "location": {"directory": cwd},
                        "agent": catalog.default_agent,
                        "model": catalog.default_model.api_value(),
                    }),
                )
                .map_err(remote)?,
            )
            .await
            .map_err(remote)?;
        let record = record(&response)?;
        let state = attached(record, cwd, catalog)?;
        self.attach_created(state.id.clone(), Ok(state), &mcp, false)
            .await
    }

    pub(crate) async fn load_session(&self, params: Value) -> Result<Value, RpcFault> {
        self.open_session(params, true, true).await
    }

    pub(crate) async fn resume_session(&self, params: Value) -> Result<Value, RpcFault> {
        self.open_session(params, false, false).await
    }

    async fn open_session(
        &self,
        params: Value,
        require_mcp: bool,
        replay: bool,
    ) -> Result<Value, RpcFault> {
        let session = session_id(&params)?;
        let requested_cwd = cwd(&params)?;
        let mcp = mcp_servers(&params, require_mcp)?;
        let response = self
            .client()
            .get_value(&session_route(SessionOperation::Get, Some(&session))?)
            .await
            .map_err(remote)?;
        let record = record(&response)?;
        let actual_cwd = session_cwd(record)?;
        if !same_durable_cwd(&actual_cwd, &requested_cwd) {
            return Err(RpcFault::invalid_params(
                "session cwd does not match its durable placement",
            ));
        }
        let catalog = Catalog::load(self.client(), &actual_cwd).await?;
        let state = attached(record, actual_cwd, catalog)?;
        let mut result = json!({
            "configOptions": state.options(),
            "modes": state.modes(),
        });
        // Replay runs before the attachment is published, so a load whose
        // replay fails leaves nothing attached behind it.
        let replayed = self
            .attach_with_replay(&state, &mcp, replay, false)
            .await
            .map_err(|(fault, _)| fault)?;
        disclose_partial_replay(&mut result, replayed);
        Ok(result)
    }

    pub(crate) async fn list_sessions(&self, params: Value) -> Result<Value, RpcFault> {
        object(&params)?;
        let cwd_filter = nullable_string(&params, "cwd")?.map(str::to_owned);
        let cursor = nullable_string(&params, "cursor")?.map(str::to_owned);
        let mut pairs = vec![("order", "desc"), ("limit", "100")];
        if let Some(cwd) = cwd_filter.as_deref() {
            if !Path::new(cwd).is_absolute() {
                return Err(RpcFault::invalid_params("cwd must be absolute"));
            }
            pairs.push(("directory", cwd));
        }
        if let Some(cursor) = cursor.as_deref() {
            pairs.push(("cursor", cursor));
        }
        let request = pairs.iter().fold(
            session_route(SessionOperation::List, None)?,
            |request, (key, value)| request.with_query(key, value),
        );
        let response = self.client().get_value(&request).await.map_err(remote)?;
        let rows = response
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| RpcFault::internal("session list response is malformed"))?;
        let sessions = rows
            .iter()
            .map(|row| {
                Ok(json!({
                    "sessionId": required_string(row, "id")?,
                    "cwd": session_cwd(row)?,
                    "title": required_string(row, "title")?,
                }))
            })
            .collect::<Result<Vec<_>, RpcFault>>()?;
        let mut result = json!({"sessions": sessions});
        if let Some(next) = response
            .get("cursor")
            .and_then(|value| value.get("next"))
            .and_then(Value::as_str)
        {
            result["nextCursor"] = json!(next);
        }
        Ok(result)
    }

    pub(crate) async fn delete_session(&self, params: Value) -> Result<Value, RpcFault> {
        let session = session_id(&params)?;
        self.client()
            .send_wire_empty(&session_route(SessionOperation::Delete, Some(&session))?)
            .await
            .map_err(remote)?;
        self.detach(&session).await;
        Ok(json!({}))
    }

    pub(crate) async fn fork_session(&self, params: Value) -> Result<Value, RpcFault> {
        let session = session_id(&params)?;
        let requested_cwd = cwd(&params)?;
        let mcp = mcp_servers(&params, false)?;
        // Validate the parent's durable placement before mutating store state
        // so a mismatched fork cwd never leaves behind an orphan child session.
        let parent = self
            .client()
            .get_value(&session_route(SessionOperation::Get, Some(&session))?)
            .await
            .map_err(remote)?;
        let parent_cwd = session_cwd(record(&parent)?)?;
        if !same_durable_cwd(&parent_cwd, &requested_cwd) {
            return Err(RpcFault::invalid_params(
                "fork cwd does not match the durable parent placement",
            ));
        }
        let catalog = Catalog::load(self.client(), &parent_cwd).await?;
        let forked = self.client().fork_session(&session).await.map_err(remote)?;
        let id = forked.data().get().id().get().as_inner().clone();
        let prepared = (|| {
            let record = serde_json::to_value(forked.data().get())
                .map_err(|_| RpcFault::internal("forked session record could not be encoded"))?;
            let actual_cwd = session_cwd(&record)?;
            if !same_durable_cwd(&actual_cwd, &requested_cwd) {
                return Err(RpcFault::invalid_params(
                    "fork cwd does not match the durable parent placement",
                ));
            }
            attached(&record, actual_cwd, catalog)
        })();
        self.attach_created(id, prepared, &mcp, true).await
    }

    /// Keep the typed identity even when projecting or replaying a fork fails.
    async fn attach_created(
        &self,
        id: SessionId,
        prepared: Result<AttachedSession, RpcFault>,
        mcp: &[McpRegistration],
        replay: bool,
    ) -> Result<Value, RpcFault> {
        let state = match prepared {
            Ok(state) => state,
            Err(fault) => {
                let epoch = self.windows.session_epoch(&id);
                if self.rollback_still_unclaimed(&id, epoch).await {
                    self.try_rollback_created(&id, epoch, false).await;
                }
                return Err(fault);
            }
        };
        match self.attach_with_replay(&state, mcp, replay, true).await {
            Ok(replayed) => {
                let mut result = json!({
                    "sessionId": state.id.as_str(),
                    "configOptions": state.options(),
                    "modes": state.modes(),
                });
                disclose_partial_replay(&mut result, replayed);
                Ok(result)
            }
            Err((fault, released_epoch)) => {
                if let Some(epoch) = released_epoch {
                    if self.rollback_still_unclaimed(&id, epoch).await {
                        self.try_rollback_created(&id, epoch, true).await;
                    }
                }
                Err(fault)
            }
        }
    }

    async fn rollback_still_unclaimed(&self, id: &SessionId, expected_epoch: u64) -> bool {
        !self.windows.has_holder(id)
            && self.windows.session_epoch(id) == expected_epoch
            && !self.sessions.lock().await.contains_key(id)
    }

    async fn try_rollback_created(
        &self,
        id: &SessionId,
        expected_epoch: u64,
        had_local_window: bool,
    ) {
        if let Err(error) = self
            .rollback_created_session(id, expected_epoch, had_local_window)
            .await
        {
            if let Ok(peer) = self.peer() {
                peer.diagnostic(format!("Session {id} rollback refused: {}", error.message));
            }
        }
    }

    async fn rollback_created_session(
        &self,
        id: &SessionId,
        expected_epoch: u64,
        had_local_window: bool,
    ) -> Result<(), RpcFault> {
        let request =
            session_route(SessionOperation::Delete, Some(id))?.with_query("if_unmodified", "1");
        let waits: &[u64] = if had_local_window {
            &[25, 50, 100, 200]
        } else {
            &[]
        };
        for attempt in 0..=waits.len() {
            if !self.rollback_still_unclaimed(id, expected_epoch).await {
                return Ok(());
            }
            match self.client().send_wire_empty(&request).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    if attempt < waits.len() && is_attached_window_refusal(&error) {
                        tokio::time::sleep(std::time::Duration::from_millis(waits[attempt])).await;
                        continue;
                    }
                    return Err(remote(error));
                }
            }
        }
        unreachable!()
    }

    pub(crate) async fn close_session(&self, params: Value) -> Result<Value, RpcFault> {
        let session = session_id(&params)?;
        if !self.sessions.lock().await.contains_key(&session) {
            // Release any in-flight attach claim on this connection without
            // interrupting a session owned by another client.
            self.detach(&session).await;
            return Ok(json!({}));
        }
        let gate = self.prompt_gates.get(&session).await;
        // Closing ends this client's running turn and every prompt queued
        // behind it, so none starts on a Session being closed. Closing a
        // window is not a stop of the Session: a turn another client is
        // running keeps going, and the service's last-window rule stops a
        // turn no remaining window watches.
        gate.cancel_registered();
        let _closing = gate.reserve_interrupt().await;
        // The stop settles before the detach: the turn it ends reads how,
        // and reports an unanswered stop as an error, never a cancel.
        let interrupt = gate
            .stop_own_input(|input| self.send_interrupt(&session, input))
            .await;
        self.detach(&session).await;
        if let Err(error) = interrupt {
            self.peer()?
                .diagnostic(format!("ACP close interrupt refused: {}", error.message));
        }
        Ok(json!({}))
    }

    pub(crate) async fn set_session_mode(&self, params: Value) -> Result<Value, RpcFault> {
        let session = session_id(&params)?;
        let mode = required_string(&params, "modeId")?;
        self.select_mode(&session, mode).await?;
        Ok(json!({}))
    }

    async fn select_mode(
        &self,
        session: &SessionId,
        mode: &str,
    ) -> Result<AttachedSession, RpcFault> {
        let Some(selected) = SessionMode::parse(mode) else {
            // Older ACP clients selected the agent through set_mode. An
            // agent selection has no authority to change enforcement mode.
            return self.select_attached_agent(session, mode).await;
        };
        let gate = self.prompt_gates.get(session).await;
        let _selection = gate.reserve_admission().await;
        let mut current = self.require_session(session).await?;
        self.client()
            .select_session_mode(session, selected)
            .await
            .map_err(mode_remote)?;
        current.session_mode = selected;
        if let Some(state) = self.sessions.lock().await.get_mut(session) {
            state.session_mode = selected;
        }
        Ok(current)
    }

    async fn select_attached_agent(
        &self,
        session: &SessionId,
        agent: &str,
    ) -> Result<AttachedSession, RpcFault> {
        let gate = self.prompt_gates.get(session).await;
        let _selection = gate.reserve_admission().await;
        let mut current = self.require_session(session).await?;
        if !current.catalog.has_agent(agent) {
            return Err(RpcFault::invalid_params("unknown session mode or agent"));
        }
        self.client()
            .send_wire_empty(
                &route::json(
                    session_route(SessionOperation::AgentSelect, Some(session))?,
                    &json!({"agent": agent}),
                )
                .map_err(remote)?,
            )
            .await
            .map_err(remote)?;
        current.agent = agent.to_owned();
        if let Some(state) = self.sessions.lock().await.get_mut(session) {
            state.agent.clone_from(&current.agent);
        }
        Ok(current)
    }

    pub(crate) async fn set_config_option(&self, params: Value) -> Result<Value, RpcFault> {
        let session = session_id(&params)?;
        let config = required_string(&params, "configId")?;
        let value = required_string(&params, "value")?;
        let mut current = self.require_session(&session).await?;
        match config {
            "model" => current.model = current.catalog.select_model(value)?,
            "effort" => current.model = current.catalog.select_effort(&current.model, value)?,
            "mode" => {
                if SessionMode::parse(value).is_none() {
                    return Err(RpcFault::invalid_params("mode must be plan or implement"));
                }
                let selected = self.select_mode(&session, value).await?;
                return Ok(json!({"configOptions": selected.options()}));
            }
            "agent" => {
                let selected = self.select_attached_agent(&session, value).await?;
                return Ok(json!({"configOptions": selected.options()}));
            }
            _ => {
                return Err(RpcFault::invalid_params(
                    "unknown session configuration option",
                ))
            }
        }
        self.client()
            .send_wire_empty(
                &route::json(
                    session_route(SessionOperation::ModelSelect, Some(&session))?,
                    &json!({"model": current.model.api_value()}),
                )
                .map_err(remote)?,
            )
            .await
            .map_err(remote)?;
        if let Some(state) = self.sessions.lock().await.get_mut(&session) {
            state.model = current.model.clone();
        }
        Ok(json!({
            "configOptions": current.options(),
        }))
    }

    pub(super) async fn prepare_cancel(
        self: Arc<Self>,
        params: Value,
    ) -> Result<Option<impl Future<Output = Result<(), RpcFault>>>, RpcFault> {
        let session = session_id(&params)?;
        self.require_session(&session).await?;
        let gate = self.prompt_gates.get(&session).await;
        let woken = gate.woken();
        Ok(gate.cancel(move |input| async move {
            // A prompt still queued behind a woken turn is withdrawn, and the
            // turn its client is being shown stops with it.
            let behind = woken.filter(|woken| *woken != input);
            let stopped = self.send_interrupt(&session, input).await;
            match behind {
                Some(woken) => stopped.and(self.send_interrupt(&session, woken).await),
                None => stopped,
            }
        }))
    }

    /// Stop this client's own `input`: the service withdraws it while it is
    /// still queued, or stops the run it was promoted into.
    ///
    /// A stop that names its input means the same thing however often it is
    /// sent: once the input is withdrawn or its run has ended, a repeat
    /// changes nothing. So a request whose answer was lost is sent again, a
    /// bounded number of times, rather than left to guess whether it landed.
    pub(super) async fn send_interrupt(
        &self,
        session: &SessionId,
        input: String,
    ) -> Result<(), RpcFault> {
        const ATTEMPTS: u32 = 4;
        let _slot = self
            .interrupt_slots
            .acquire()
            .await
            .map_err(|_| RpcFault::internal("ACP interrupt admission closed"))?;
        let mut delay = std::time::Duration::from_millis(50);
        let mut attempt = 1;
        loop {
            match self.client().stop_input(session, &input).await {
                Ok(()) => return Ok(()),
                Err(error) if attempt < ATTEMPTS && super::client_slot::unanswered(&error) => {
                    tokio::time::sleep(delay).await;
                    delay = delay.saturating_mul(2);
                    attempt += 1;
                }
                Err(error) => return Err(remote(error)),
            }
        }
    }

    /// Settle an attach that failed. The window it alone held is gone, and
    /// with it, once the service's grace ends, the servers it registered.
    async fn release_attach(&self, session: &SessionId, generation: u64) -> Option<u64> {
        let released = self.windows.release_claim_wait(session, generation).await;
        if released.is_some() {
            self.registered_mcp.forget(session).await;
        }
        released
    }

    /// Claim `state`'s window, emit command catalog and optional history
    /// replay, set its MCP servers, and publish only if the claimed window is
    /// still live. `created` says this request made the Session.
    /// On error returns `(fault, released_last)` so creation rollback only
    /// runs when no other attach on this connection owns `state.id`.
    /// On success returns where a bounded replay stopped, if it did.
    async fn attach_with_replay(
        &self,
        state: &AttachedSession,
        mcp: &[McpRegistration],
        replay: bool,
        created: bool,
    ) -> Result<Option<String>, (RpcFault, Option<u64>)> {
        // A Session becomes promptable only with its window held, so a client
        // that goes at any point after this still leaves a window to lose.
        let generation = self.hold_window(&state.id).await?;
        if let Err(error) = self.notify_available_commands(state).await {
            let released = self.release_attach(&state.id, generation).await;
            return Err((error, released));
        }
        let mut continuation = None;
        if replay {
            match self.replay(state).await {
                Ok(stopped) => continuation = stopped,
                Err(error) => {
                    let released = self.release_attach(&state.id, generation).await;
                    return Err((error, released));
                }
            }
        }
        // Last, because it changes the Session for its other clients too: an
        // attach that fails earlier leaves their servers as they were. A
        // Session just created has none to withdraw.
        let mut confirmed = None;
        if !(created && mcp.is_empty()) {
            match self.attach_mcp(&state.id, mcp).await {
                Ok(held) => confirmed = Some(held),
                Err(error) => {
                    let released = self.release_attach(&state.id, generation).await;
                    return Err((error, released));
                }
            }
        }
        let published = {
            let mut sessions = self.sessions.lock().await;
            // Detaching releases the window under this same lock, and publish
            // re-checks that the lease is still live after MCP and replay.
            if self.windows.publish(&state.id, generation) {
                let mut attached = state.clone();
                attached.mcp = mcp.to_vec();
                attached.generation = generation;
                sessions.insert(state.id.clone(), attached);
                true
            } else {
                false
            }
        };
        if !published {
            if let Some(confirmed) = confirmed.as_mut().filter(|_| !created) {
                self.restore_mcp(&state.id, confirmed).await;
            }
            drop(confirmed);
            let released = self.release_attach(&state.id, generation).await;
            return Err((
                RpcFault::internal(format!(
                    "session {} lost its window while it was being attached; attach it again to use it",
                    state.id
                )),
                released,
            ));
        }
        Ok(continuation)
    }

    async fn notify_available_commands(&self, state: &AttachedSession) -> Result<(), RpcFault> {
        let mut commands = state
            .catalog
            .commands
            .iter()
            .chain(state.catalog.skills.iter())
            .filter_map(|value| {
                let name = value.get("name")?.as_str()?;
                if name == "compact" {
                    return None;
                }
                Some(json!({
                    "name": name,
                    "description": value.get("description").and_then(Value::as_str).unwrap_or(""),
                }))
            })
            .collect::<Vec<_>>();
        // Commands are namespaced by the Product fold. A colliding skill
        // cannot replace the built-in either; make its refusal visible.
        commands.push(json!({
            "name": "compact",
            "description": if state.catalog.names("compact") {
                "Compact before your next message; configured /compact is unavailable because this name is reserved"
            } else { "Compact the conversation before your next message" },
        }));
        self.peer()?
            .notification(
                "session/update",
                json!({
                    "sessionId": state.id.as_str(),
                    "update": {
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": commands,
                    }
                }),
            )
            .await
            .map_err(|_| RpcFault::internal("ACP command catalog notification failed"))
    }

    /// Hold `session`'s window, reusing the one this connection already keeps,
    /// and refuse the attach unless the service holds it within [`WINDOW_WAIT`].
    /// A refused attach settles its claim; the window goes only once no
    /// published Session and no other waiting attach shares it.
    /// Returns the generation of the holder that keeps it.
    async fn hold_window(&self, session: &SessionId) -> Result<u64, (RpcFault, Option<u64>)> {
        let peer = self.peer().map_err(|fault| (fault, None))?.clone();
        let registered = Arc::clone(&self.registered_mcp);
        let mut claim = self
            .windows
            .hold(self.client_slot(), peer, registered, session);
        let settled = tokio::time::timeout(WINDOW_WAIT, claim.settled()).await;
        let reason = match settled {
            Ok(Ok(Lease::Held | Lease::Borrowed)) => return Ok(claim.generation),
            Ok(Ok(Lease::Lost(reason))) => reason,
            Ok(Ok(Lease::Opening | Lease::Lending) | Err(_)) => {
                "stopped before it opened".to_owned()
            }
            Err(_) => format!("did not open within {}s", WINDOW_WAIT.as_secs()),
        };
        let released = self
            .windows
            .release_claim_wait(session, claim.generation)
            .await;
        Err((
            RpcFault::internal(format!(
                "the service did not hold a window on session {session}: it {reason}. \
                 Without one, a turn this client left behind could not be stopped; \
                 retry once the service accepts event subscriptions"
            )),
            released,
        ))
    }

    /// Stop serving `session` and release its window together, under the
    /// sessions lock that publishing an attach checks its window under.
    async fn detach(&self, session: &SessionId) {
        let mut sessions = self.sessions.lock().await;
        sessions.remove(session);
        self.windows.release(session);
        self.registered_mcp.forget(session).await;
        self.door.forget(session).await;
        drop(sessions);
        self.prompt_gates.remove(session).await;
    }

    /// Admit a prompt for an attached session: the session it names, and
    /// its place in that session's prompt order.
    pub(super) async fn register_prompt(
        &self,
        params: &Value,
    ) -> Result<(AttachedSession, super::turns::PromptIntent), RpcFault> {
        if !self.is_initialized() {
            return Err(RpcFault::invalid_request(
                "initialize must be the first ACP request",
            ));
        }
        let session = session_id(params)?;
        let state = self.require_session(&session).await?;
        let intent = self.prompt_gates.get(&session).await.register();
        Ok((state, intent))
    }

    pub(crate) async fn require_session(
        &self,
        session: &SessionId,
    ) -> Result<AttachedSession, RpcFault> {
        self.sessions
            .lock()
            .await
            .get(session)
            .cloned()
            .ok_or_else(|| {
                RpcFault::invalid_params_with_data(
                    "session is not attached to this ACP connection",
                    json!({"sessionId": session.as_str()}),
                )
            })
    }
}

/// How long attaching waits for the service to hold the Session's window.
const WINDOW_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// A replay that stopped at its bound says so in the attach result, with the
/// history cursor the rest starts from, besides the notice in the transcript.
fn disclose_partial_replay(result: &mut Value, continuation: Option<String>) {
    if let Some(cursor) = continuation {
        result["_meta"] = json!({"grapt/replay": {"complete": false, "nextCursor": cursor}});
    }
}

pub(crate) fn session_id(params: &Value) -> Result<SessionId, RpcFault> {
    required_string(params, "sessionId")?
        .parse()
        .map_err(|_| RpcFault::invalid_params("sessionId is malformed"))
}

fn attached(record: &Value, cwd: String, catalog: Catalog) -> Result<AttachedSession, RpcFault> {
    let id = required_string(record, "id")?
        .parse()
        .map_err(|_| RpcFault::internal("ordinary API returned a malformed session id"))?;
    let model = record
        .get("model")
        .filter(|value| !value.is_null())
        .map(|value| ModelRef {
            provider: value
                .get("providerID")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            id: value
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            variant: value
                .get("variant")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
        .filter(|model| !model.provider.is_empty() && !model.id.is_empty())
        .unwrap_or_else(|| catalog.default_model.clone());
    let agent = record
        .get("agent")
        .and_then(Value::as_str)
        .unwrap_or(&catalog.default_agent)
        .to_owned();
    Ok(AttachedSession {
        id,
        generation: 0,
        cwd,
        catalog,
        model,
        agent,
        session_mode: record
            .get("mode")
            .and_then(Value::as_str)
            .and_then(SessionMode::parse)
            .unwrap_or_default(),
        mcp: Vec::new(),
    })
}

fn mode_remote(error: crate::ApiClientError) -> RpcFault {
    let body = match &error {
        crate::ApiClientError::StatusDetail { status, detail }
            if *status == http::StatusCode::BAD_REQUEST =>
        {
            serde_json::from_str::<grapt_api::wire::InvalidRequestErrorDto>(detail).ok()
        }
        _ => None,
    };
    let kind = body
        .as_ref()
        .and_then(|body| body.kind().as_value())
        .map(|kind| kind.as_str());
    match kind {
        Some(grapt_api::wire::SESSION_MODE_BUSY_KIND) => RpcFault::session_mode_busy(),
        Some(grapt_api::wire::SESSION_MODE_CAPACITY_KIND) => RpcFault::session_mode_capacity(),
        Some(_) | None => remote(error),
    }
}

fn session_route(
    op: SessionOperation,
    id: Option<&grapt_types::SessionId>,
) -> Result<grapt_client::WireRequest, RpcFault> {
    route::to(Operation::Session(op), id).map_err(remote)
}

fn is_attached_window_refusal(error: &crate::client::ApiClientError) -> bool {
    let crate::client::ApiClientError::StatusDetail { status, detail } = error else {
        return false;
    };
    if *status != http::StatusCode::BAD_REQUEST {
        return false;
    }
    serde_json::from_str::<grapt_api::wire::InvalidRequestErrorDto>(detail)
        .ok()
        .is_some_and(|decoded| decoded.message().get().as_str() == "Session has an attached window")
}

fn remote(error: crate::ApiClientError) -> RpcFault {
    RpcFault::internal(format!("ordinary API request failed: {error}"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use std::{sync::Arc, time::Duration};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::{net::TcpListener, sync::Notify};

    /// Answer what an attach of `ses_1` in `cwd` asks, and tell `replaced` once
    /// its servers were. A window stays open for as long as this runs.
    async fn serve(listener: TcpListener, cwd: String, replaced: Arc<Notify>) {
        let mut windows = Vec::new();
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = [0; 8192];
            let read = stream.read(&mut request).await.unwrap_or_default();
            let request = String::from_utf8_lossy(&request[..read]);
            let path = request.split(['?', ' ']).nth(1).unwrap_or_default();
            let model = json!({"providerID":"vendor","id":"model","name":"Model","enabled":true,"variants":[]});
            let body = match path {
                "/api/event" => {
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
                    let _ = stream.write_all(head.as_bytes()).await;
                    windows.push(stream);
                    continue;
                }
                "/api/session/ses_1" => json!({"data":{"id":"ses_1","title":"ACP","agent":"build",
                    "location":{"directory":cwd},"model":{"providerID":"vendor","id":"model"}}}),
                "/api/model/default" => json!({"data":model}),
                "/api/model" => json!({"data":[model]}),
                "/api/agent" => json!({"data":[
                    {"id":"build","name":"Build","mode":"primary","hidden":false}]}),
                _ => json!({"data":[]}),
            }
            .to_string();
            let answer = if path == "/api/mcp" {
                "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_owned()
            } else {
                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
            };
            let _ = stream.write_all(answer.as_bytes()).await;
            if path == "/api/mcp" {
                replaced.notify_one();
            }
        }
    }

    /// Between the service's answer and the attach being published, a prompt
    /// would still find the servers of the attach before this one, and send
    /// them again. So nothing may take the set until both are done.
    #[tokio::test]
    async fn an_attach_keeps_its_server_set_until_it_is_published(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/", listener.local_addr()?);
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let replaced = Arc::new(Notify::new());
        let server = tokio::spawn(serve(listener, cwd.clone(), Arc::clone(&replaced)));
        let client = crate::ApiClient::loopback_within(
            crate::ClientEndpoint::attributed_loopback(&endpoint)?,
            None,
            crate::CliLimits::production(),
            Duration::from_secs(5),
            Duration::from_secs(5),
        )?;
        let service = super::AcpService::new(client, 1, None);
        let (output, mut frames) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                if let crate::acp::peer::Outbound::Message { settled, .. } = frame {
                    let _ = settled.send(Ok(()));
                }
            }
        });
        service.bind_peer(crate::acp::peer::Peer::new(output, 65_536))?;
        let session = "ses_1".parse()?;
        let slot = service.registered_mcp.confirmed(&session).await;

        let unpublished = service.sessions.lock().await;
        let tools = json!([{"name":"tools","command":"runner","args":[],"env":[]}]);
        let params = json!({"sessionId":"ses_1","cwd":cwd,"mcpServers":tools});
        let attaching = service.resume_session(params);
        tokio::pin!(attaching);
        let answered = async {
            replaced.notified().await;
            // Long enough for the attach to read its answer and go on.
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        tokio::select! {
            attached = &mut attaching => {
                return Err(format!("attached unpublished: {:?}", attached.map_err(|e| e.message)).into());
            }
            answered = tokio::time::timeout(Duration::from_secs(10), answered) => answered?,
        }
        assert!(slot.try_lock().is_err(), "a prompt could send the old set");
        drop(unpublished);
        attaching.await.map_err(|fault| fault.message)?;
        assert_eq!(slot.lock().await.as_ref().map(Vec::len), Some(1));
        let attached = service.require_session(&session).await;
        assert_eq!(attached.map_err(|fault| fault.message)?.mcp.len(), 1);
        server.abort();
        Ok(())
    }

    #[test]
    fn mode_refusal_maps_service_capacity_to_its_own_wire_reason() {
        let fault = super::mode_remote(crate::ApiClientError::StatusDetail {
            status: http::StatusCode::BAD_REQUEST,
            detail: json!({
                "_tag": "InvalidRequestError",
                "kind": "session-mode-capacity",
                "field": "mode",
                "message": "Retry the mode change shortly.",
            })
            .to_string(),
        });
        let value = fault.value();
        assert_eq!(value["code"], -32000);
        assert_eq!(value["data"]["reason"], "session-mode-capacity");
        assert!(fault.message.contains("Retry"));
    }
}
