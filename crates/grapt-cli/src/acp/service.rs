//! Connection-local state and request dispatch.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{Mutex, OnceCell, Semaphore};

use super::client_slot::{ClientSlot, ReconnectPolicy};
use super::peer::{AcpConnectionError, Peer};
use super::session_state::{AttachedSession, RegisteredMcp};
use super::timing;
use super::wire::{
    Reply, RpcFault, ACP_PROTOCOL_VERSION, BACKGROUND_EVENTS, BACKGROUND_TURN_ENDED,
    BACKGROUND_WORK_ENDED,
};
use crate::ApiClient;

#[derive(Debug)]
pub(crate) struct AcpService {
    client: Arc<ClientSlot>,
    pub(super) timing: Arc<timing::AcpTiming>,
    initialized: AtomicBool,
    client_capabilities: OnceLock<ClientCapabilities>,
    pub(super) sessions: Mutex<BTreeMap<grapt_types::SessionId, AttachedSession>>,
    pub(super) registered_mcp: Arc<RegisteredMcp>,
    /// A window lease on each attached Session, released as it detaches.
    pub(super) windows: super::window::Windows,
    /// Serialized prompt turns and their cancels, per attached Session.
    pub(super) prompt_gates: super::turns::PromptGates,
    pub(super) interrupt_slots: Semaphore,
    /// Where a prompt's own input id comes from, before the service answers.
    input_ids: Option<grapt_client::input_ids::ClientInputIds>,
    /// What `_grapt/api` has under way and holds for the client.
    pub(super) door: super::door::Door,
    peer: OnceCell<Peer>,
}

#[derive(Debug, Clone, Copy)]
struct ClientCapabilities {
    write_text_file: bool,
    /// Whether it takes the notifications [`BACKGROUND_EVENTS`] adds.
    background_events: bool,
    /// Whether it asked for `_grapt/api`.
    door: bool,
}

impl AcpService {
    pub(crate) fn new(
        client: ApiClient,
        interrupt_limit: usize,
        reconnect: Option<ReconnectPolicy>,
    ) -> Arc<Self> {
        Arc::new(Self {
            client: Arc::new(ClientSlot::new(client, reconnect)),
            timing: timing::AcpTiming::bounded(Arc::new(timing::DiagnosticClock::new())),
            initialized: AtomicBool::new(false),
            client_capabilities: OnceLock::new(),
            sessions: Mutex::new(BTreeMap::new()),
            registered_mcp: Arc::default(),
            windows: super::window::Windows::default(),
            prompt_gates: super::turns::PromptGates::default(),
            interrupt_slots: Semaphore::new(interrupt_limit),
            input_ids: grapt_client::input_ids::ClientInputIds::seed(),
            door: super::door::Door::default(),
            peer: OnceCell::new(),
        })
    }

    /// A fresh id for one prompt's input, chosen before it is sent so a stop
    /// can name it even if the service's answer never arrives.
    pub(super) fn mint_input(&self) -> Result<String, RpcFault> {
        use grapt_types::IdAuthority as _;
        let ids = self.input_ids()?;
        Ok(format!("msg_{}", ids.mint().as_str()))
    }

    pub(super) fn input_ids(&self) -> Result<&grapt_client::input_ids::ClientInputIds, RpcFault> {
        self.input_ids
            .as_ref()
            .ok_or_else(|| RpcFault::internal("prompt input ids are unavailable"))
    }

    pub(crate) fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    /// Register a prompt on the inbound reader before handing its work to a
    /// task. A `_grapt/api` call comes with the `room` its answer has.
    pub(super) async fn prepare_request(
        self: Arc<Self>,
        method: String,
        params: Value,
        room: Option<usize>,
    ) -> impl Future<Output = Result<Reply, RpcFault>> {
        let prompt = if method == "session/prompt" {
            Some(self.register_prompt(&params).await)
        } else {
            None
        };
        async move {
            if let Some(registered) = prompt {
                let (state, intent) = registered?;
                return self.prompt(params, state, intent).await.map(Reply::Value);
            }
            if let Some(room) = room {
                return Box::pin(self.door_call(params, room)).await;
            }
            let answered = self.handle_request(&method, params).await;
            answered.map(Reply::Value)
        }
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
        // ACP negotiates by having the client propose its latest protocol
        // version and the agent reply with the highest version it speaks.
        if request.protocol_version < ACP_PROTOCOL_VERSION {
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
        let background_events = request
            .client_capabilities
            .get("_meta")
            .and_then(|value| value.get(BACKGROUND_EVENTS))
            == Some(&Value::Bool(true));
        let door = super::door::asked_for(&request.client_capabilities);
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
            .set(ClientCapabilities {
                write_text_file,
                background_events,
                door,
            })
            .map_err(|_| RpcFault::internal("client capabilities were already bound"))?;

        Ok(json!({
            "protocolVersion": ACP_PROTOCOL_VERSION,
            "agentCapabilities": {
                "loadSession": true,
                "mcpCapabilities": {
                    "http": true,
                    "sse": false,
                    // `mcpServers` serve only the Session they are given to,
                    // however the client spells its `cwd`.
                    "_meta": {"grapt/mcpServers": {"scope": "session", "normalizedCwd": true}}
                },
                "promptCapabilities": {"embeddedContext": true, "image": true},
                "sessionCapabilities": {
                    "close": {},
                    "delete": {},
                    "fork": {},
                    "list": {},
                    "resume": {}
                },
                // Each only for a client that asks, by the same name in its own
                // capabilities' `_meta`.
                "_meta": {
                    (BACKGROUND_EVENTS): {
                        "version": 1,
                        "notifications": [BACKGROUND_TURN_ENDED, BACKGROUND_WORK_ENDED]
                    },
                    (super::door::CAPABILITY): super::door::advertisement()
                }
            },
            "authMethods": [],
            "agentInfo": {"name": "Grapt", "version": grapt_types::RELEASE_VERSION}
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
        Err(RpcFault::invalid_params_with_data(
            "no interactive authentication method is advertised",
            json!({"methodId": method}),
        ))
    }

    pub(crate) fn client(&self) -> &ClientSlot {
        &self.client
    }

    pub(super) fn client_slot(&self) -> Arc<ClientSlot> {
        Arc::clone(&self.client)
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

    /// Whether the client asked to be told of background turns and work.
    pub(super) fn tells_background(&self) -> bool {
        self.client_capabilities
            .get()
            .is_some_and(|capabilities| capabilities.background_events)
    }

    /// Whether `method` is the door, and the client asked for it.
    pub(super) fn opens_door(&self, method: &str) -> bool {
        method == super::door::METHOD
            && self
                .client_capabilities
                .get()
                .is_some_and(|capabilities| capabilities.door)
    }
}
