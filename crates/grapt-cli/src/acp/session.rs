//! Connection-local attachments over durable product sessions.

use std::{future::Future, path::Path, sync::Arc};

use grapt_types::{SessionId, SessionMode};
use serde_json::{json, Map, Value};

use super::catalog::{Catalog, ModelRef};
use super::session_state::{AttachedSession, McpRegistration};
use super::window::Lease;
use super::{AcpService, RpcFault};
use grapt_client::api::route;
use grapt_client::contract::Operation;

impl AcpService {
    pub(crate) async fn new_session(&self, params: Value) -> Result<Value, RpcFault> {
        let cwd = cwd(&params)?;
        let mcp = mcp_servers(&params, true)?;
        let catalog = Catalog::load(self.client(), &cwd).await?;
        let response = self
            .client()
            .send_wire::<Value>(
                &route::json(
                    route::to(Operation::SessionCreate, None).map_err(remote)?,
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
        let result = json!({
            "sessionId": state.id.as_str(),
            "configOptions": state.options(),
            "modes": state.modes(),
        });
        self.register_mcp(&state, &mcp).await?;
        self.attach(state).await?;
        Ok(result)
    }

    pub(crate) async fn load_session(&self, params: Value) -> Result<Value, RpcFault> {
        let session = session_id(&params)?;
        let requested_cwd = cwd(&params)?;
        let mcp = mcp_servers(&params, true)?;
        let response = self
            .client()
            .send_wire::<Value>(&route::to(Operation::SessionGet, Some(&session)).map_err(remote)?)
            .await
            .map_err(remote)?;
        let record = record(&response)?;
        let actual_cwd = session_cwd(record)?;
        if actual_cwd != requested_cwd {
            return Err(RpcFault::invalid_params(
                "session cwd does not match its durable placement",
            ));
        }
        let catalog = Catalog::load(self.client(), &actual_cwd).await?;
        let state = attached(record, actual_cwd, catalog)?;
        let result = json!({
            "configOptions": state.options(),
            "modes": state.modes(),
        });
        self.register_mcp(&state, &mcp).await?;
        self.attach(state.clone()).await?;
        self.replay(&state).await?;
        Ok(result)
    }

    pub(crate) async fn resume_session(&self, params: Value) -> Result<Value, RpcFault> {
        let session = session_id(&params)?;
        let requested_cwd = cwd(&params)?;
        let mcp = mcp_servers(&params, false)?;
        let response = self
            .client()
            .send_wire::<Value>(&route::to(Operation::SessionGet, Some(&session)).map_err(remote)?)
            .await
            .map_err(remote)?;
        let record = record(&response)?;
        let actual_cwd = session_cwd(record)?;
        if actual_cwd != requested_cwd {
            return Err(RpcFault::invalid_params(
                "session cwd does not match its durable placement",
            ));
        }
        let catalog = Catalog::load(self.client(), &actual_cwd).await?;
        let state = attached(record, actual_cwd, catalog)?;
        let result = json!({
            "configOptions": state.options(),
            "modes": state.modes(),
        });
        self.register_mcp(&state, &mcp).await?;
        self.attach(state).await?;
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
            route::to(Operation::SessionList, None).map_err(remote)?,
            |request, (key, value)| request.with_query(key, value),
        );
        let response = self
            .client()
            .send_wire::<Value>(&request)
            .await
            .map_err(remote)?;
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
            .send_wire_empty(&route::to(Operation::SessionDelete, Some(&session)).map_err(remote)?)
            .await
            .map_err(remote)?;
        self.detach(&session).await;
        self.registered_mcp.lock().await.remove(&session);
        Ok(json!({}))
    }

    pub(crate) async fn fork_session(&self, params: Value) -> Result<Value, RpcFault> {
        let session = session_id(&params)?;
        let requested_cwd = cwd(&params)?;
        let mcp = mcp_servers(&params, false)?;
        // The one typed fork path (ApiClient::fork_session), re-encoded in the
        // wire shape the ACP session helpers read: location, id, model, agent.
        let forked = self.client().fork_session(&session).await.map_err(remote)?;
        let record = serde_json::to_value(forked.data().get())
            .map_err(|_| RpcFault::internal("forked session record could not be encoded"))?;
        let record = &record;
        let actual_cwd = session_cwd(record)?;
        if actual_cwd != requested_cwd {
            return Err(RpcFault::invalid_params(
                "fork cwd does not match the durable parent placement",
            ));
        }
        let catalog = Catalog::load(self.client(), &actual_cwd).await?;
        let state = attached(record, actual_cwd, catalog)?;
        let result = json!({
            "sessionId": state.id.as_str(),
            "configOptions": state.options(),
            "modes": state.modes(),
        });
        self.register_mcp(&state, &mcp).await?;
        self.attach(state.clone()).await?;
        self.replay(&state).await?;
        Ok(result)
    }

    pub(crate) async fn close_session(&self, params: Value) -> Result<Value, RpcFault> {
        let session = session_id(&params)?;
        let gate = self.prompt_gates.get(&session).await;
        // Closing ends the running turn and every prompt queued behind it
        // before the interrupt, so none starts on a Session being closed.
        gate.cancel_registered();
        let _closing = gate.reserve_interrupt().await;
        let interrupt = gate
            .interrupt_after_submit(self.send_interrupt(&session))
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
                    route::to(Operation::SessionAgentSelect, Some(session)).map_err(remote)?,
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
                    route::to(Operation::SessionModelSelect, Some(&session)).map_err(remote)?,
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
        Ok(gate.cancel(async move { self.send_interrupt(&session).await }))
    }

    async fn send_interrupt(&self, session: &SessionId) -> Result<(), RpcFault> {
        let _slot = self
            .interrupt_slots
            .acquire()
            .await
            .map_err(|_| RpcFault::internal("ACP interrupt admission closed"))?;
        self.client().interrupt(session).await.map_err(remote)
    }

    async fn register_mcp(
        &self,
        session: &AttachedSession,
        servers: &[McpRegistration],
    ) -> Result<(), RpcFault> {
        for server in servers {
            let key = format!("{}:{}", server.name, server.config);
            let reserved = self
                .registered_mcp
                .lock()
                .await
                .entry(session.id.clone())
                .or_default()
                .insert(key.clone());
            if !reserved {
                continue;
            }
            let request = route::named(Operation::McpAdd, None, &server.name)
                .map(|request| route::located(request, Some(&session.cwd)))
                .and_then(|request| route::json(request, &json!({"config": server.config})));
            let added = match request {
                Ok(request) => self.client().send_wire_empty(&request).await,
                Err(error) => Err(error),
            };
            if let Err(error) = added {
                if let Some(current) = self.registered_mcp.lock().await.get_mut(&session.id) {
                    current.remove(&key);
                }
                return Err(remote(error));
            }
        }
        Ok(())
    }

    async fn attach(&self, state: AttachedSession) -> Result<(), RpcFault> {
        // A Session becomes promptable only with its window held, so a client
        // that goes at any point after this still leaves a window to lose.
        let generation = self.hold_window(&state.id).await?;
        let commands = state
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
        let mut commands = commands;
        commands.push(json!({
            "name": "compact",
            "description": if state.catalog.names("compact") {
                "Compact before your next message; configured /compact is unavailable because this name is reserved"
            } else { "Compact the conversation before your next message" },
        }));
        {
            let mut sessions = self.sessions.lock().await;
            // Detaching releases the window under this same lock, so a holder
            // gone here means the Session was closed while it was attaching.
            if !self.windows.publish(&state.id, generation) {
                self.windows.release_claim(&state.id, generation);
                return Err(RpcFault::internal(format!(
                    "session {} was closed while it was being attached; attach it again to use it",
                    state.id
                )));
            }
            sessions.insert(state.id.clone(), state.clone());
        }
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
    async fn hold_window(&self, session: &SessionId) -> Result<u64, RpcFault> {
        let mut claim = self
            .windows
            .hold(self.client(), self.peer()?.clone(), session);
        let settled = tokio::time::timeout(
            WINDOW_WAIT,
            claim.lease.wait_for(|lease| *lease != Lease::Opening),
        )
        .await
        .map(|settled| settled.map(|lease| lease.clone()));
        let reason = match settled {
            Ok(Ok(Lease::Held)) => return Ok(claim.generation),
            Ok(Ok(Lease::Lost(reason))) => reason,
            Ok(Ok(Lease::Opening) | Err(_)) => "stopped before it opened".to_owned(),
            Err(_) => format!("did not open within {}s", WINDOW_WAIT.as_secs()),
        };
        self.windows.release_claim(session, claim.generation);
        Err(RpcFault::internal(format!(
            "the service did not hold a window on session {session}: it {reason}. \
             Without one, a turn this client left behind could not be stopped; \
             retry once the service accepts event subscriptions"
        )))
    }

    /// Stop serving `session` and release its window together, under the
    /// sessions lock that publishing an attach checks its window under.
    async fn detach(&self, session: &SessionId) {
        let mut sessions = self.sessions.lock().await;
        sessions.remove(session);
        self.windows.release(session);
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
        cwd,
        catalog,
        model,
        agent,
        session_mode: record
            .get("mode")
            .and_then(Value::as_str)
            .and_then(SessionMode::parse)
            .unwrap_or_default(),
    })
}

fn cwd(params: &Value) -> Result<String, RpcFault> {
    let value = required_string(params, "cwd")?;
    if !Path::new(value).is_absolute() {
        return Err(RpcFault::invalid_params("cwd must be absolute"));
    }
    Ok(value.to_owned())
}

fn mcp_servers(params: &Value, required: bool) -> Result<Vec<McpRegistration>, RpcFault> {
    let servers = match params.get("mcpServers") {
        Some(Value::Array(servers)) => servers,
        None if !required => return Ok(Vec::new()),
        _ => return Err(RpcFault::invalid_params("mcpServers must be an array")),
    };
    if servers.len() > 256 {
        return Err(RpcFault::invalid_params(
            "mcpServers exceeds its 256-server bound",
        ));
    }
    servers.iter().map(mcp_server).collect()
}

fn mcp_server(value: &Value) -> Result<McpRegistration, RpcFault> {
    let fields = value
        .as_object()
        .ok_or_else(|| RpcFault::invalid_params("each MCP server must be an object"))?;
    let name = bounded_string(fields, "name", 1_024)?.to_owned();
    let config = match fields.get("type") {
        None => {
            exact_keys(fields, &["name", "command", "args", "env"])?;
            stdio(fields)?
        }
        Some(Value::String(kind)) if kind == "stdio" => {
            exact_keys(fields, &["type", "name", "command", "args", "env"])?;
            stdio(fields)?
        }
        Some(Value::String(kind)) if kind == "http" => {
            exact_keys(fields, &["type", "name", "url", "headers"])?;
            let url = bounded_string(fields, "url", 4_096)?;
            let parsed = url::Url::parse(url)
                .map_err(|_| RpcFault::invalid_params("MCP HTTP URL is invalid"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(RpcFault::invalid_params(
                    "MCP HTTP URL must use HTTP or HTTPS",
                ));
            }
            let headers = name_value_map(fields, "headers")?;
            json!({"type":"remote", "url":parsed.to_string(), "headers":headers, "oauth":false})
        }
        Some(Value::String(kind)) if matches!(kind.as_str(), "sse" | "acp") => {
            return Err(RpcFault::invalid_params(format!(
                "MCP transport {kind} is not supported"
            )))
        }
        _ => return Err(RpcFault::invalid_params("MCP server type is invalid")),
    };
    Ok(McpRegistration { name, config })
}

/// A stdio server: its command line and environment, run locally.
fn stdio(fields: &Map<String, Value>) -> Result<Value, RpcFault> {
    let command = bounded_string(fields, "command", 32_768)?;
    let args = string_pairs(fields, "args", false, 128)?;
    let env = name_value_map(fields, "env")?;
    let mut argv = Vec::with_capacity(args.len().saturating_add(1));
    argv.push(Value::String(command.to_owned()));
    argv.extend(args.into_iter().map(Value::String));
    Ok(json!({"type":"local", "command":argv, "environment":env}))
}

/// Refuse fields outside `allowed`; ACP's `_meta` extension is always allowed.
fn exact_keys(fields: &Map<String, Value>, allowed: &[&str]) -> Result<(), RpcFault> {
    if fields
        .keys()
        .all(|key| key == "_meta" || allowed.contains(&key.as_str()))
    {
        Ok(())
    } else {
        Err(RpcFault::invalid_params(
            "MCP server contains an unknown field",
        ))
    }
}

fn bounded_string<'a>(
    fields: &'a Map<String, Value>,
    key: &'static str,
    maximum: usize,
) -> Result<&'a str, RpcFault> {
    fields
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= maximum)
        .ok_or_else(|| {
            RpcFault::invalid_params(format!(
                "MCP {key} must be a non-empty string within {maximum} bytes"
            ))
        })
}

fn string_pairs(
    fields: &Map<String, Value>,
    key: &'static str,
    optional: bool,
    maximum: usize,
) -> Result<Vec<String>, RpcFault> {
    let Some(value) = fields.get(key) else {
        return if optional {
            Ok(Vec::new())
        } else {
            Err(RpcFault::invalid_params(format!("MCP {key} is required")))
        };
    };
    let rows = value
        .as_array()
        .filter(|rows| rows.len() <= maximum)
        .ok_or_else(|| RpcFault::invalid_params(format!("MCP {key} must be a bounded array")))?;
    rows.iter()
        .map(|value| {
            value
                .as_str()
                .filter(|value| value.len() <= 32_768)
                .map(str::to_owned)
                .ok_or_else(|| RpcFault::invalid_params(format!("MCP {key} entry is invalid")))
        })
        .collect()
}

fn name_value_map(
    fields: &Map<String, Value>,
    key: &'static str,
) -> Result<Map<String, Value>, RpcFault> {
    let rows = fields
        .get(key)
        .and_then(Value::as_array)
        .filter(|rows| rows.len() <= 256)
        .ok_or_else(|| RpcFault::invalid_params(format!("MCP {key} must be a bounded array")))?;
    let mut result = Map::new();
    for row in rows {
        let pair = row
            .as_object()
            .ok_or_else(|| RpcFault::invalid_params(format!("MCP {key} entry is invalid")))?;
        exact_keys(pair, &["name", "value"])?;
        let name = bounded_string(pair, "name", 1_024)?;
        let value = bounded_string(pair, "value", 32_768)?;
        result.insert(name.to_owned(), Value::String(value.to_owned()));
    }
    Ok(result)
}

fn object(value: &Value) -> Result<(), RpcFault> {
    if value.is_object() {
        Ok(())
    } else {
        Err(RpcFault::invalid_params("parameters must be an object"))
    }
}

fn record(value: &Value) -> Result<&Value, RpcFault> {
    value
        .get("data")
        .filter(|value| value.is_object())
        .ok_or_else(|| RpcFault::internal("ordinary session response is malformed"))
}

fn session_cwd(value: &Value) -> Result<String, RpcFault> {
    value
        .get("location")
        .and_then(|location| location.get("directory"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| RpcFault::internal("session placement is malformed"))
}

fn required_string<'a>(value: &'a Value, key: &'static str) -> Result<&'a str, RpcFault> {
    object(value)?;
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| RpcFault::invalid_params(format!("{key} must be a non-empty string")))
}

fn nullable_string<'a>(value: &'a Value, key: &'static str) -> Result<Option<&'a str>, RpcFault> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(RpcFault::invalid_params(format!(
            "{key} must be a string or null"
        ))),
    }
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

fn remote(error: crate::ApiClientError) -> RpcFault {
    RpcFault::internal(format!("ordinary API request failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::mcp_servers;
    use grapt_client::api::route;
    use grapt_client::contract::Operation;
    use serde_json::json;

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

    #[test]
    fn acp_mcp_servers_translate_both_supported_shapes_and_escape_names() {
        let result = mcp_servers(
            &json!({"mcpServers":[
                {"name":"tools", "command":"runner", "args":["serve"],
                 "env":[{"name":"TOKEN", "value":"private"}]},
                {"type":"http", "name":"docs/api", "url":"https://example.com/mcp",
                 "headers":[{"name":"Authorization", "value":"Bearer private"}]}
            ]}),
            true,
        );
        let Ok(servers) = result else {
            panic!("valid MCP declarations were refused: {result:?}");
        };
        assert_eq!(servers.len(), 2);
        assert_eq!(
            servers[0].config,
            json!({"type":"local", "command":["runner","serve"], "environment":{"TOKEN":"private"}})
        );
        assert_eq!(
            servers[1].config,
            json!({"type":"remote", "url":"https://example.com/mcp", "headers":{"Authorization":"Bearer private"}, "oauth":false})
        );
        let added = route::named(Operation::McpAdd, None, &servers[1].name);
        assert!(added.is_ok_and(|request| request.path() == "/api/mcp/docs%2Fapi"));
    }

    #[test]
    fn typed_stdio_servers_and_meta_fields_are_accepted() {
        let result = mcp_servers(
            &json!({"mcpServers":[
                {"type":"stdio", "name":"tools", "command":"runner", "args":["serve"],
                 "env":[{"name":"TOKEN", "value":"private", "_meta":{}}], "_meta":{"trace":1}},
                {"type":"http", "name":"docs", "url":"https://example.com/mcp",
                 "headers":[{"name":"X", "value":"y", "_meta":{}}], "_meta":{}}
            ]}),
            true,
        );
        let Ok(servers) = result else {
            panic!("ACP MCP declarations with _meta were refused: {result:?}");
        };
        assert_eq!(
            servers[0].config,
            json!({"type":"local", "command":["runner","serve"], "environment":{"TOKEN":"private"}})
        );
        assert_eq!(servers[1].config["headers"], json!({"X":"y"}));
    }

    #[test]
    fn unsupported_or_open_mcp_shapes_are_refused_before_remote_effects() {
        for value in [
            json!({"mcpServers":[{"type":"websocket", "name":"odd", "url":"https://example.com"}]}),
            json!({"mcpServers":[{"type":7, "name":"odd", "command":"runner", "args":[], "env":[]}]}),
            json!({"mcpServers":[{"type":"stdio", "name":"local", "args":[], "env":[]}]}),
            json!({"mcpServers":[{"type":"stdio", "name":"local", "command":"runner", "args":[], "env":[], "url":"https://example.com"}]}),
            json!({"mcpServers":[{"type":"stdio", "name":"local", "command":"runner", "args":[], "env":[{"name":"A", "value":"b", "extra":1}]}]}),
            json!({"mcpServers":[{"type":"sse", "name":"legacy", "url":"https://example.com"}]}),
            json!({"mcpServers":[{"type":"http", "name":"open", "url":"https://example.com", "headers":[], "extra":true}]}),
            json!({"mcpServers":[{"name":"local", "command":"runner", "args":[], "env":[], "extra":true}]}),
        ] {
            assert!(mcp_servers(&value, true).is_err());
        }
    }
}
