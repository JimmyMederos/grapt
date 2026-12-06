//! The seat's host over StateEngine's local IPC, with the owner's authority.
//! A connection is opened on first use and dropped after any failure, so the
//! next command rediscovers the endpoint: that covers a host restart. The
//! mail subscription has a connection of its own, since a subscription takes
//! its connection over.
//! Linux and Windows can check the connected server; elsewhere every command
//! and subscription refuses with that reason.
use super::config::SeatConfig;
use super::mail;
#[cfg(any(target_os = "linux", windows))]
use super::publisher::Body;
use super::publisher::{SeatHost, SeatSession, SeatTurn};
use grapt_stateengine_ipc::{Activity, AgentId};
use std::sync::{Arc, OnceLock};

pub(super) struct IpcSeatHost {
    config: SeatConfig,
    /// The seat's agent, as the first activity receipt named it.
    agent: Arc<OnceLock<AgentId>>,
    #[cfg(any(target_os = "linux", windows))]
    connection: Option<grapt_stateengine_ipc::Connection<grapt_stateengine_ipc::NativeStream>>,
    /// This process's own identity, hashed once: its image cannot change.
    #[cfg(any(target_os = "linux", windows))]
    binding: Option<grapt_stateengine_ipc::PeerBinding>,
}

impl IpcSeatHost {
    pub(super) fn new(config: SeatConfig, agent: Arc<OnceLock<AgentId>>) -> Self {
        Self {
            config,
            agent,
            #[cfg(any(target_os = "linux", windows))]
            connection: None,
            #[cfg(any(target_os = "linux", windows))]
            binding: None,
        }
    }
}

/// The seat agent's mail notices over a connection of their own.
pub(super) struct IpcMailSource {
    config: SeatConfig,
    #[cfg(any(target_os = "linux", windows))]
    binding: Option<grapt_stateengine_ipc::PeerBinding>,
}

impl IpcMailSource {
    pub(super) fn new(config: SeatConfig) -> Self {
        Self {
            config,
            #[cfg(any(target_os = "linux", windows))]
            binding: None,
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
impl mail::Source for IpcMailSource {
    type Feed = Unsupported;

    async fn subscribe(
        &mut self,
        _agent: &AgentId,
        _after: Option<grapt_stateengine_ipc::EventCursor>,
    ) -> Result<Unsupported, String> {
        let _ = &self.config;
        Err(UNSUPPORTED.to_owned())
    }
}

/// No subscription opens on this platform.
#[cfg(not(any(target_os = "linux", windows)))]
pub(super) enum Unsupported {}

#[cfg(not(any(target_os = "linux", windows)))]
impl mail::Feed for Unsupported {
    async fn next(&mut self) -> Result<grapt_stateengine_ipc::StreamFrame, String> {
        match *self {}
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
impl SeatHost for IpcSeatHost {
    async fn activity(&mut self, _state: Activity) -> Result<SeatSession, String> {
        Err(UNSUPPORTED.to_owned())
    }

    async fn turn(&mut self, _seat: &SeatSession, _turn: &SeatTurn) -> Result<(), String> {
        let _ = (&self.config, &self.agent);
        Err(UNSUPPORTED.to_owned())
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
const UNSUPPORTED: &str =
    "StateEngine seats need a verified host connection, which this platform cannot check yet";

#[cfg(any(target_os = "linux", windows))]
mod native {
    use super::*;
    use grapt_stateengine_ipc::{
        connect, discover, observe_self, verify_binary, Capabilities, Connection, Endpoint,
        EventCursor, EventKind, EventStream, HandshakeOptions, IdempotencyKey, IpcError,
        NativeStream, PeerBinding, PublishTurn, StreamFrame, SubscribeRequest, TurnModel, TurnRole,
        DEFAULT_REPLY_BYTES, EVENTS_CAPABILITY,
    };
    use std::time::Duration;

    const MAX_IMAGE_BYTES: u64 = 1 << 32;
    /// The bound on one connection or call, so a stalled host costs one report.
    const CALL_BUDGET: Duration = Duration::from_secs(10);
    const OFFERED: [&str; 3] = [
        "ipc.capabilities",
        "session.publish_turn",
        "session.activity",
    ];
    const MAIL_OFFERED: [&str; 2] = ["ipc.capabilities", EVENTS_CAPABILITY];
    /// The bound on one frame of the mail subscription.
    const MAIL_BATCH_BYTES: u32 = 65_536;

    /// A verified, negotiated connection offering `offered`. This process's
    /// identity is hashed into `binding` the first time.
    async fn open(
        config: &SeatConfig,
        binding: &mut Option<PeerBinding>,
        offered: &[&str],
    ) -> Result<Connection<NativeStream>, String> {
        let (home, binary) = (config.home.clone(), config.binary.clone());
        let known = binding.clone();
        // Hashing images and reading the endpoint block, so they run off
        // this thread and the call budget can still end the attempt.
        let (observed, endpoint) =
            tokio::task::spawn_blocking(move || -> Result<(PeerBinding, Endpoint), IpcError> {
                let observed = match known {
                    Some(observed) => observed,
                    None => observe_self(MAX_IMAGE_BYTES)?,
                };
                let endpoint = discover(&home, &observed.principal)?;
                verify_binary(&binary, &endpoint.file().image_sha256, MAX_IMAGE_BYTES)?;
                Ok((observed, endpoint))
            })
            .await
            .map_err(|_| "the StateEngine endpoint check did not finish".to_owned())?
            .map_err(|error| error.to_string())?;
        *binding = Some(observed.clone());
        let pin = endpoint.file().image_sha256;
        let peer = connect(&endpoint, &observed.principal, &pin, MAX_IMAGE_BYTES)
            .await
            .map_err(|error| error.to_string())?;
        let nonce = grapt_store::OsEntropy::draw_256().map_err(|error| error.to_string())?;
        let options = HandshakeOptions {
            expected_generation: None,
            maximum_reply_bytes: DEFAULT_REPLY_BYTES,
            capabilities: Capabilities::Offer(
                offered.iter().map(|name| (*name).to_owned()).collect(),
            ),
        };
        Connection::open(peer, &observed, *nonce.expose(), &options)
            .await
            .map_err(|error| error.to_string())
    }

    impl mail::Source for IpcMailSource {
        type Feed = EventStream<NativeStream>;

        /// Opening and subscribing share the call budget. The stream owns a
        /// separate per-frame deadline so a silent host can be reconnected.
        async fn subscribe(
            &mut self,
            agent: &AgentId,
            after: Option<EventCursor>,
        ) -> Result<EventStream<NativeStream>, String> {
            let attempt = async {
                let connection = open(&self.config, &mut self.binding, &MAIL_OFFERED).await?;
                connection
                    .subscribe(SubscribeRequest {
                        project_id: Some(self.config.project.clone()),
                        agent_id: Some(agent.clone()),
                        after_cursor: after,
                        filter: vec![EventKind::MailNotice],
                        max_batch_bytes: MAIL_BATCH_BYTES,
                    })
                    .await
                    .map_err(|error| error.to_string())
            };
            tokio::time::timeout(CALL_BUDGET, attempt)
                .await
                .unwrap_or_else(|_| {
                    Err(format!("StateEngine did not answer within {CALL_BUDGET:?}"))
                })
        }
    }

    impl mail::Feed for EventStream<NativeStream> {
        async fn next(&mut self) -> Result<StreamFrame, String> {
            EventStream::next(self)
                .await
                .map_err(|error| error.to_string())
        }
    }

    impl IpcSeatHost {
        /// Run `call` on a live connection within the budget; any failure
        /// drops the connection.
        async fn with<T>(
            &mut self,
            call: impl AsyncFnOnce(&mut Connection<NativeStream>) -> Result<T, String>,
        ) -> Result<T, String> {
            let attempt = async {
                if self.connection.is_none() {
                    self.connection = Some(open(&self.config, &mut self.binding, &OFFERED).await?);
                }
                match self.connection.as_mut() {
                    Some(connection) => call(connection).await,
                    None => Err("the StateEngine connection is unavailable".to_owned()),
                }
            };
            let outcome = tokio::time::timeout(CALL_BUDGET, attempt)
                .await
                .unwrap_or_else(|_| {
                    Err(format!("StateEngine did not answer within {CALL_BUDGET:?}"))
                });
            if outcome.is_err() {
                self.connection = None;
            }
            outcome
        }
    }

    impl SeatHost for IpcSeatHost {
        async fn activity(&mut self, state: Activity) -> Result<SeatSession, String> {
            let (agent, project) = (self.config.agent.clone(), self.config.project.clone());
            let seat = self
                .with(async move |connection| {
                    connection
                        .report_activity(&agent, &project, state)
                        .await
                        .map(|receipt| SeatSession {
                            agent: receipt.agent_id,
                            session: receipt.session_id,
                        })
                        .map_err(|error| error.to_string())
                })
                .await?;
            // A seat's agent never changes, so the first receipt names it.
            let _known = self.agent.set(seat.agent.clone());
            Ok(seat)
        }

        async fn turn(&mut self, seat: &SeatSession, turn: &SeatTurn) -> Result<(), String> {
            let mut published = PublishTurn {
                idempotency_key: IdempotencyKey(format!("grapt-turn-{}", turn.vendor_turn)),
                target_agent_id: Some(seat.agent.clone()),
                session_id: Some(seat.session.clone()),
                conversation_id: turn.conversation.clone(),
                harness: "grapt".to_owned(),
                model: TurnModel {
                    provider: turn.provider.clone(),
                    model: turn.model.clone(),
                },
                vendor_turn_id: turn.vendor_turn.clone(),
                occurred_at_us: turn.occurred_at_us,
                role: TurnRole::Assistant,
                body_text: None,
                body_omitted_bytes: 0,
                content_sha256: turn.digest,
                usage: None,
                diff_summary: None,
                decision: None,
                nesting: None,
            };
            match &turn.body {
                Body::Whole(text) => published.body_text = Some(text.clone()),
                Body::Omitted(bytes) => published.body_omitted_bytes = *bytes,
            }
            // A body the host's prose bound refuses travels by size alone.
            if published.check().is_err() {
                omit_body(&mut published);
            }
            let project = self.config.project.clone();
            self.with(async move |connection| {
                let mut outcome = connection.publish_turn(&project, &published).await;
                // So does one whose whole request would not fit in a frame.
                if matches!(outcome, Err(IpcError::OutgoingFrame { .. }))
                    && omit_body(&mut published)
                {
                    outcome = connection.publish_turn(&project, &published).await;
                }
                outcome.map(drop).map_err(|error| error.to_string())
            })
            .await
        }
    }

    /// Send the body by its size alone; whether there was text to drop.
    fn omit_body(turn: &mut PublishTurn) -> bool {
        match turn.body_text.take() {
            Some(text) => {
                turn.body_omitted_bytes = text.len() as u64;
                true
            }
            None => false,
        }
    }
}
