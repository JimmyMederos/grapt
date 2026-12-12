//! Connection-local state and request dispatch.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{Mutex, OnceCell, Semaphore};

use super::peer::{AcpConnectionError, Peer};
use super::session::session_id;
use super::session_state::AttachedSession;
use super::timing;
use super::wire::{RpcFault, ACP_PROTOCOL_VERSION};
use crate::ApiClient;

#[derive(Debug)]
pub(crate) struct AcpService {
    client: ApiClient,
    pub(super) timing: Arc<timing::AcpTiming>,
    initialized: AtomicBool,
    client_capabilities: OnceLock<ClientCapabilities>,
    pub(super) sessions: Mutex<BTreeMap<grapt_types::SessionId, AttachedSession>>,
    pub(super) registered_mcp: Mutex<BTreeMap<grapt_types::SessionId, BTreeSet<String>>>,
    /// A window lease on each attached Session, released as it detaches.
    pub(super) windows: super::window::Windows,
    /// Serialized prompt turns and their cancels, per attached Session.
    pub(super) prompt_gates: super::turns::PromptGates,
    pub(super) interrupt_slots: Semaphore,
    peer: OnceCell<Peer>,
}

/// Grapt's one authentication method: `grapt login`, run by the client in a terminal.
const LOGIN_METHOD: &str = "grapt-login";

#[derive(Debug, Clone, Copy)]
struct ClientCapabilities {
    write_text_file: bool,
}

impl AcpService {
    pub(crate) fn new(client: ApiClient, interrupt_limit: usize) -> Arc<Self> {
        Arc::new(Self {
            client,
            timing: timing::AcpTiming::bounded(Arc::new(timing::DiagnosticClock::new())),
            initialized: AtomicBool::new(false),
            client_capabilities: OnceLock::new(),
            sessions: Mutex::new(BTreeMap::new()),
            registered_mcp: Mutex::new(BTreeMap::new()),
            windows: super::window::Windows::default(),
            prompt_gates: super::turns::PromptGates::default(),
            interrupt_slots: Semaphore::new(interrupt_limit),
            peer: OnceCell::new(),
        })
    }

    pub(crate) fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    /// Register a prompt on the inbound reader before handing its work to a task.
    pub(super) async fn prepare_request(
        self: Arc<Self>,
        method: String,
        params: Value,
    ) -> impl Future<Output = Result<Value, RpcFault>> {
        let prompt = if method == "session/prompt" {
            Some(self.register_prompt(&params).await)
        } else {
            None
        };
        async move {
            if let Some(registered) = prompt {
                let (state, intent) = registered?;
                return self.prompt(params, state, intent).await;
            }
            self.handle_request(&method, params).await
        }
    }

    async fn register_prompt(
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

    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcFault> {
        match method {
            "initialize" => self.initialize(params),
            "authenticate" => self.authenticate(params),
            _ if !self.is_initialized() => Err(RpcFault::invalid_request(
                "initialize must be the first ACP request",
            )),
            "session/new" => self.new_session(params).await,
            "session/load" => self.load_session(params).await,
            "session/list" => self.list_sessions(params).await,
            "session/delete" => self.delete_session(params).await,
            "session/fork" => self.fork_session(params).await,
            "session/resume" => self.resume_session(params).await,
            "session/close" => self.close_session(params).await,
            "session/set_mode" => self.set_session_mode(params).await,
            "session/set_config_option" => self.set_config_option(params).await,
            _ => Err(RpcFault::method_not_found(method)),
        }
    }

    pub(super) async fn prepare_notification(
        self: Arc<Self>,
        method: &str,
        params: Value,
    ) -> Result<Option<impl Future<Output = Result<(), RpcFault>>>, RpcFault> {
        if !self.is_initialized() {
            return Err(RpcFault::invalid_request(
                "initialize must precede ACP notifications",
            ));
        }
        match method {
            "session/cancel" => self.prepare_cancel(params).await,
            _ => Err(RpcFault::method_not_found(method)),
        }
    }

    fn initialize(&self, params: Value) -> Result<Value, RpcFault> {
        // Optional fields a newer client adds (`_meta` and the like) are
        // ignored; the ones Grapt reads are still checked.
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct InitializeParams {
            protocol_version: u64,
            #[serde(default)]
            client_capabilities: Value,
            #[serde(default)]
            client_info: Option<Value>,
        }

        let request: InitializeParams = serde_json::from_value(params)
            .map_err(|_| RpcFault::invalid_params("invalid initialize parameters"))?;
        if request.protocol_version != ACP_PROTOCOL_VERSION {
            return Err(RpcFault::invalid_params("unsupported protocol version"));
        }
        if !request.client_capabilities.is_object() {
            return Err(RpcFault::invalid_params(
                "clientCapabilities must be an object",
            ));
        }
        if request
            .client_info
            .as_ref()
            .is_some_and(|value| !value.is_object())
        {
            return Err(RpcFault::invalid_params("clientInfo must be an object"));
        }
        let write_text_file = request
            .client_capabilities
            .get("fs")
            .and_then(|value| value.get("writeTextFile"))
            .and_then(Value::as_bool)
            == Some(true);
        if self
            .initialized
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(RpcFault::invalid_request(
                "initialize may be requested exactly once",
            ));
        }
        self.client_capabilities
            .set(ClientCapabilities { write_text_file })
            .map_err(|_| RpcFault::internal("client capabilities were already bound"))?;

        Ok(json!({
            "protocolVersion": ACP_PROTOCOL_VERSION,
            "agentCapabilities": {
                "loadSession": true,
                "mcpCapabilities": {"http": true, "sse": false},
                "promptCapabilities": {"embeddedContext": true, "image": true},
                "sessionCapabilities": {
                    "close": {},
                    "delete": {},
                    "fork": {},
                    "list": {},
                    "resume": {}
                }
            },
            "authMethods": [{
                "id": LOGIN_METHOD,
                "name": "Sign in with Grapt",
                "description": "Connect a provider in the terminal with `grapt login`",
                "type": "terminal",
                "args": ["login"],
                "_meta": {
                    "terminal-auth": {
                        "command": "grapt",
                        "args": ["login"],
                        "label": "Sign in with Grapt"
                    }
                }
            }],
            "agentInfo": {"name": "Grapt", "version": env!("CARGO_PKG_VERSION")}
        }))
    }

    fn authenticate(&self, params: Value) -> Result<Value, RpcFault> {
        if !self.is_initialized() {
            return Err(RpcFault::invalid_request(
                "initialize must precede authentication",
            ));
        }
        let method = params
            .as_object()
            .and_then(|value| value.get("methodId"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if method == LOGIN_METHOD {
            // The client ran `grapt login` in a terminal; the credentials it
            // stored are read by the service when a turn needs a provider.
            return Ok(json!({}));
        }
        Err(RpcFault::invalid_params_with_data(
            format!("unknown authentication method; Grapt offers {LOGIN_METHOD}"),
            json!({"methodId": method}),
        ))
    }

    pub(crate) fn client(&self) -> &ApiClient {
        &self.client
    }

    pub(crate) fn bind_peer(&self, peer: Peer) -> Result<(), AcpConnectionError> {
        self.peer.set(peer).map_err(|_| AcpConnectionError::Task)
    }

    pub(crate) fn peer(&self) -> Result<&Peer, RpcFault> {
        self.peer
            .get()
            .ok_or_else(|| RpcFault::internal("ACP transport is not bound"))
    }

    pub(crate) fn client_writes_files(&self) -> bool {
        self.client_capabilities
            .get()
            .is_some_and(|capabilities| capabilities.write_text_file)
    }
}
