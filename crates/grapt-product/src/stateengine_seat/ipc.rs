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
}

impl IpcSeatHost {
    pub(super) fn new(config: SeatConfig, agent: Arc<OnceLock<AgentId>>) -> Self {
        Self {
            config,
            agent,
            #[cfg(any(target_os = "linux", windows))]
            connection: None,
        }
    }
}

/// The seat agent's mail notices over a connection of their own.
pub(super) struct IpcMailSource {
    config: SeatConfig,
}

impl IpcMailSource {
    pub(super) fn new(config: SeatConfig) -> Self {
        Self { config }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
impl mail::Source for IpcMailSource {
    type Feed = Unsupported;

    async fn subscribe(
        &mut self,
        _agent: &AgentId,
        _after: Option<grapt_stateengine_ipc::EventCursor>,
    ) -> Result<Unsupported, IpcSeatError> {
        let _ = &self.config;
        Err(IpcSeatError::UnsupportedPlatform)
    }
}

/// No subscription opens on this platform.
#[cfg(not(any(target_os = "linux", windows)))]
pub(super) enum Unsupported {}

#[cfg(not(any(target_os = "linux", windows)))]
impl mail::Feed for Unsupported {
    type Error = IpcSeatError;

    async fn next(&mut self) -> Result<grapt_stateengine_ipc::StreamFrame, IpcSeatError> {
        match *self {}
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
impl SeatHost for IpcSeatHost {
    type Error = IpcSeatError;

    async fn activity(&mut self, _state: Activity) -> Result<SeatSession, IpcSeatError> {
        Err(IpcSeatError::UnsupportedPlatform)
    }

    async fn turn(&mut self, _seat: &SeatSession, _turn: &SeatTurn) -> Result<(), IpcSeatError> {
        let _ = (&self.config, &self.agent);
        Err(IpcSeatError::UnsupportedPlatform)
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum IpcSeatError {
    #[cfg(not(any(target_os = "linux", windows)))]
    #[error(
        "StateEngine seats need a verified host connection, which this platform cannot check yet"
    )]
    UnsupportedPlatform,
    #[cfg(any(target_os = "linux", windows))]
    #[error("{0}")]
    Ipc(#[from] grapt_stateengine_ipc::IpcError),
    #[cfg(any(target_os = "linux", windows))]
    #[error("the StateEngine endpoint check is still held by an earlier attempt")]
    CheckHeld,
    #[cfg(any(target_os = "linux", windows))]
    #[error("the StateEngine endpoint check could not start: {0}")]
    StartCheck(#[source] std::io::Error),
    #[cfg(any(target_os = "linux", windows))]
    #[error("the StateEngine endpoint check ended without a result")]
    CheckLost(#[source] tokio::sync::oneshot::error::RecvError),
    #[cfg(any(target_os = "linux", windows))]
    #[error("{0}")]
    Nonce(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[cfg(any(target_os = "linux", windows))]
    #[error("StateEngine did not answer within {budget:?}")]
    Timeout {
        budget: std::time::Duration,
        #[source]
        source: tokio::time::error::Elapsed,
    },
    #[cfg(any(target_os = "linux", windows))]
    #[error("StateEngine reported {reported:?} for activity {expected:?}")]
    ActivityMismatch {
        reported: Activity,
        expected: Activity,
    },
}

#[cfg(any(target_os = "linux", windows))]
mod native {
    use super::*;
    use grapt_stateengine_ipc::{
        connect, discover, observe_self, verify_binary, Capabilities, Connection, Endpoint,
        EventCursor, EventKind, EventStream, HandshakeOptions, IdempotencyKey, IpcError,
        NativeStream, PeerBinding, PublishTurn, StreamFrame, SubscribeRequest, TurnModel, TurnRole,
        DEFAULT_REPLY_BYTES, EVENTS_CAPABILITY,
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    const MAX_IMAGE_BYTES: u64 = 1 << 32;
    // Both seat workers run in this same process. Cache successful identity
    // proof across their independent connections and retry a failed read.
    static SELF_BINDING: std::sync::Mutex<Option<PeerBinding>> = std::sync::Mutex::new(None);
    /// The one endpoint check, as a generation and a state packed together;
    /// see [`claim_check`]. The publisher and the mail subscription share it.
    static ENDPOINT_CHECK: AtomicU64 = AtomicU64::new(IDLE);
    /// Wakes callers waiting for a running check to end.
    static CHECK_ENDED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    /// No check runs.
    const IDLE: u64 = 0;
    /// A check runs for a caller still waiting on it.
    const RUNNING: u64 = 1;
    /// A check runs for a caller that gave up: its thread holds a stall.
    const ABANDONED: u64 = 2;
    const STATE: u64 = 0b11;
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

    /// Releases the check when its thread ends, the attempt having timed out
    /// or not, and wakes every caller waiting to run the next one.
    struct HeldEndpointCheck {
        generation: u64,
    }

    impl Drop for HeldEndpointCheck {
        fn drop(&mut self) {
            ENDPOINT_CHECK.store(self.generation << 2 | IDLE, Ordering::Release);
            CHECK_ENDED.notify_waiters();
        }
    }

    /// The caller's side of a running check. Dropped before the check
    /// answered, the caller gave up on it, so its thread holds a stall.
    struct CheckAttempt {
        generation: u64,
        answered: bool,
    }

    impl Drop for CheckAttempt {
        fn drop(&mut self) {
            if !self.answered {
                let running = self.generation << 2 | RUNNING;
                let abandoned = self.generation << 2 | ABANDONED;
                // Only this attempt's own check: a later one is not abandoned.
                if ENDPOINT_CHECK
                    .compare_exchange(running, abandoned, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    // Waiters now refuse at once instead of waiting on a stall.
                    CHECK_ENDED.notify_waiters();
                }
            }
        }
    }

    /// Take the one endpoint check. A check another caller is still waiting
    /// on is waited for, so the publisher and the mail subscription never
    /// refuse each other; a check whose caller gave up holds a stalled read,
    /// and a retry fails at once rather than stacking a thread behind it.
    async fn claim_check() -> Result<(HeldEndpointCheck, CheckAttempt), IpcSeatError> {
        loop {
            let ended = CHECK_ENDED.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            let current = ENDPOINT_CHECK.load(Ordering::Acquire);
            match current & STATE {
                IDLE => {
                    let generation = (current >> 2).wrapping_add(1);
                    if ENDPOINT_CHECK
                        .compare_exchange(
                            current,
                            generation << 2 | RUNNING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        let attempt = CheckAttempt {
                            generation,
                            answered: false,
                        };
                        return Ok((HeldEndpointCheck { generation }, attempt));
                    }
                }
                RUNNING => ended.await,
                _ => return Err(IpcSeatError::CheckHeld),
            }
        }
    }

    /// Hashing images and reading the endpoint block, so the check runs on a
    /// thread of its own, outside the service runtime's blocking pool:
    /// dropping a runtime waits for that pool, so a read stalled there would
    /// hold the process exit past its budget. The thread is detached — the
    /// call budget ends the attempt, and the thread ends once the check does.
    /// Only one check runs at a time: a concurrent caller waits for the
    /// running one, while a timed-out attempt leaves its thread held until
    /// the host answers and a retry fails at once rather than stacking
    /// another thread on the same stall.
    async fn endpoint_check(config: &SeatConfig) -> Result<(PeerBinding, Endpoint), IpcSeatError> {
        let (held, mut attempt) = claim_check().await?;
        let (home, binary) = (config.home.clone(), config.binary.clone());
        let (checked, received) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("grapt-stateengine-seat-endpoint".into())
            .spawn(move || {
                let _held = held;
                let result = (|| -> Result<(PeerBinding, Endpoint), IpcError> {
                    let observed = {
                        let mut held = SELF_BINDING.lock().map_err(|_| {
                            IpcError::PeerMismatch("client identity state is unavailable".into())
                        })?;
                        match held.as_ref() {
                            Some(observed) => observed.clone(),
                            None => {
                                let observed = observe_self(MAX_IMAGE_BYTES)?;
                                *held = Some(observed.clone());
                                observed
                            }
                        }
                    };
                    let endpoint = discover(&home, &observed.principal)?;
                    verify_binary(&binary, &endpoint.file().image_sha256, MAX_IMAGE_BYTES)?;
                    Ok((observed, endpoint))
                })();
                let _ = checked.send(result);
            })
            .map_err(IpcSeatError::StartCheck)?;
        let answer = received.await;
        attempt.answered = true;
        answer
            .map_err(IpcSeatError::CheckLost)?
            .map_err(IpcSeatError::from)
    }

    /// A verified, negotiated connection offering `offered`.
    async fn open(
        config: &SeatConfig,
        offered: &[&str],
    ) -> Result<Connection<NativeStream>, IpcSeatError> {
        let (observed, endpoint) = endpoint_check(config).await?;
        let pin = endpoint.file().image_sha256;
        let peer = connect(&endpoint, &observed.principal, &pin, MAX_IMAGE_BYTES).await?;
        let nonce = grapt_store::OsEntropy::draw_256()
            .map_err(|error| IpcSeatError::Nonce(Box::new(error)))?;
        let options = HandshakeOptions {
            expected_generation: None,
            maximum_reply_bytes: DEFAULT_REPLY_BYTES,
            capabilities: Capabilities::Offer(
                offered.iter().map(|name| (*name).to_owned()).collect(),
            ),
        };
        Connection::open(peer, &observed, *nonce.expose(), &options)
            .await
            .map_err(IpcSeatError::from)
    }

    impl mail::Source for IpcMailSource {
        type Feed = EventStream<NativeStream>;

        /// Opening and subscribing share the call budget. The stream owns a
        /// separate per-frame deadline so a silent host can be reconnected.
        async fn subscribe(
            &mut self,
            agent: &AgentId,
            after: Option<EventCursor>,
        ) -> Result<EventStream<NativeStream>, IpcSeatError> {
            let attempt = async {
                let connection = open(&self.config, &MAIL_OFFERED).await?;
                connection
                    .subscribe(SubscribeRequest {
                        project_id: Some(self.config.project.clone()),
                        agent_id: Some(agent.clone()),
                        after_cursor: after,
                        filter: vec![EventKind::MailNotice],
                        max_batch_bytes: MAIL_BATCH_BYTES,
                    })
                    .await
                    .map_err(IpcSeatError::from)
            };
            tokio::time::timeout(CALL_BUDGET, attempt)
                .await
                .map_err(|source| IpcSeatError::Timeout {
                    budget: CALL_BUDGET,
                    source,
                })?
        }
    }

    impl mail::Feed for EventStream<NativeStream> {
        type Error = IpcSeatError;

        async fn next(&mut self) -> Result<StreamFrame, IpcSeatError> {
            EventStream::next(self).await.map_err(IpcSeatError::from)
        }
    }

    impl IpcSeatHost {
        /// Keep the connection only after a complete exchange. Cancellation may
        /// leave a partial request or an unread receipt, so the future owns it.
        async fn with<T>(
            &mut self,
            call: impl AsyncFnOnce(&mut Connection<NativeStream>) -> Result<T, IpcSeatError>,
        ) -> Result<T, IpcSeatError> {
            let current = self.connection.take();
            let attempt = async {
                let mut connection = match current {
                    Some(connection) => connection,
                    None => open(&self.config, &OFFERED).await?,
                };
                let value = call(&mut connection).await?;
                self.connection = Some(connection);
                Ok(value)
            };
            tokio::time::timeout(CALL_BUDGET, attempt)
                .await
                .map_err(|source| IpcSeatError::Timeout {
                    budget: CALL_BUDGET,
                    source,
                })?
        }
    }

    impl SeatHost for IpcSeatHost {
        type Error = IpcSeatError;

        async fn activity(&mut self, state: Activity) -> Result<SeatSession, IpcSeatError> {
            let (agent, project) = (self.config.agent.clone(), self.config.project.clone());
            let seat = self
                .with(async move |connection| {
                    let receipt = connection.report_activity(&agent, &project, state).await?;
                    if receipt.state != state {
                        return Err(IpcSeatError::ActivityMismatch {
                            reported: receipt.state,
                            expected: state,
                        });
                    }
                    Ok(SeatSession {
                        agent: receipt.agent_id,
                        session: receipt.session_id,
                    })
                })
                .await?;
            // A seat's agent never changes, so the first receipt names it.
            let _known = self.agent.set(seat.agent.clone());
            Ok(seat)
        }

        async fn turn(&mut self, seat: &SeatSession, turn: &SeatTurn) -> Result<(), IpcSeatError> {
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
                outcome.map(drop).map_err(IpcSeatError::from)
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
