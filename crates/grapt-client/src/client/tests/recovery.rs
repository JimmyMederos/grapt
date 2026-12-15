//! Retry scheduling is bounded; authorization and malformed DTOs stay fatal.
use super::*;
use std::time::Duration;

#[derive(Debug, Default)]
struct RecoveryPeer {
    inner: ContractDouble,
    subscribed: bool,
    fail_reconnect: bool,
    fail_history: bool,
    after_send: bool,
    hold_snapshot: bool,
    response: Option<WireResponse>,
    attempts: usize,
    cancellations: usize,
    polls: usize,
}

impl RecoveryPeer {
    fn new(inner: ContractDouble, subscribed: bool) -> Self {
        Self {
            inner,
            subscribed,
            fail_reconnect: !subscribed,
            ..Self::default()
        }
    }
}

impl Transport for RecoveryPeer {
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        if matches!(
            request.operation(),
            Operation::Session(SessionOperation::MessageList | SessionOperation::Snapshot)
        ) {
            self.attempts += 1;
            if std::mem::take(&mut self.fail_history) {
                if self.after_send {
                    return Err(TransportError::AfterSend {
                        reason: "read head: timed out".into(),
                    });
                }
                return Ok(WireResponse {
                    status: 503,
                    body: Vec::new(),
                });
            }
        }
        self.inner.call(request)
    }
}

impl Connection for RecoveryPeer {
    fn subscribed(&self) -> bool {
        self.subscribed
    }
    fn resubscribe(&mut self) {}
    fn poll_frame(&mut self) -> Result<FramePoll, TransportError> {
        if self.fail_reconnect {
            Ok(FramePoll::Idle)
        } else {
            self.inner.poll_frame()
        }
    }
    fn begin_reconnect(&mut self) -> Result<Option<bool>, TransportError> {
        self.attempts += 1;
        if self.fail_reconnect {
            return Err(TransportError::Unavailable {
                reason: "fixture disconnected".into(),
            });
        }
        self.subscribed = true;
        Ok(Some(true))
    }
    fn begin_read(
        &mut self,
        request: &WireRequest,
    ) -> Result<Option<WireResponse>, TransportError> {
        if self.fail_reconnect {
            return Ok(self.response.take());
        }
        if self.hold_snapshot
            && request.operation() == Operation::Session(SessionOperation::Snapshot)
        {
            self.response = Some(self.inner.call(request)?);
            return Ok(None);
        }
        self.call(request).map(Some)
    }
    fn poll_read(&mut self) -> Result<Option<WireResponse>, TransportError> {
        self.polls += 1;
        if self.fail_reconnect {
            return Err(TransportError::Unavailable {
                reason: "fixture timed out".into(),
            });
        }
        Ok(self.response.take())
    }
    fn cancel_read(&mut self) {
        self.cancellations += usize::from(self.response.take().is_some());
    }
}

fn retry_client() -> Client<RecoveryPeer> {
    Client::new(
        RecoveryPeer::new(ContractDouble::new(), false),
        Bounds::PRODUCTION,
    )
}

#[test]
fn failed_reconnect_waits_and_caps_backoff() -> Result<(), ClientError> {
    let mut client = retry_client();
    client.pump_at(Duration::ZERO)?;
    client.pump_at(Duration::from_millis(249))?;
    assert_eq!(
        client.peer_mut().attempts,
        1,
        "input polls must not launch a retry storm"
    );
    client.pump_at(Duration::from_millis(250))?;
    assert_eq!(client.peer_mut().attempts, 2);
    for seconds in [1, 2, 4, 8, 12, 16] {
        client.pump_at(Duration::from_secs(seconds))?;
    }
    let attempts = client.peer_mut().attempts;
    client.pump_at(Duration::from_millis(19_999))?;
    assert_eq!(client.peer_mut().attempts, attempts);
    client.pump_at(Duration::from_secs(20))?;
    assert_eq!(client.peer_mut().attempts, attempts + 1);
    assert_eq!(client.connection_status(), ConnectionStatus::Offline);
    Ok(())
}

#[test]
fn a_history_timeout_preserves_the_app_but_auth_and_bad_dtos_do_not() -> Result<(), ClientError> {
    let sid = crate::wire::session_id("ses_000000000001")?;
    let mut client = retry_client();
    client.selected = Some(sid.clone());
    client.pump_at(Duration::ZERO)?;
    client.pump_at(Duration::from_millis(50))?;
    assert!(client.recovery.history.is_none() && !client.stream_state().is_live());
    for (status, body) in [(401, Vec::new()), (200, b"not a message page".to_vec())] {
        let mut client = retry_client();
        client.selected = Some(sid.clone());
        client.peer_mut().response = Some(WireResponse { status, body });
        assert!(client.pump_at(Duration::ZERO).is_err(), "{status} fatal");
    }
    Ok(())
}

#[test]
fn quiet_open_subscription_wakes_for_failed_history_then_returns_to_timerless_idle(
) -> Result<(), ClientError> {
    for after_send in [false, true] {
        let mut inner = ContractDouble::new();
        let session = seed(&mut inner, "quiet");
        let mut peer = RecoveryPeer::new(inner, true);
        peer.after_send = after_send;
        let mut client = Client::new(peer, Bounds::PRODUCTION);
        client.select(&session)?;
        assert_eq!(
            client.recovery_wait_at(Duration::ZERO),
            Some(Duration::from_millis(10))
        );
        client.pump_at(Duration::ZERO)?;
        assert_eq!(client.recovery_wait_at(Duration::ZERO), None);
        client.peer_mut().fail_history = true;
        assert!(client.stream_state().is_live());
        client
            .peer_mut()
            .inner
            .run_turn(&session, "refresh this history", "recovered reply");
        client.pump_at(Duration::ZERO)?;
        let attempts = client.peer_mut().attempts;
        assert!(
            client.peer_mut().subscribed(),
            "no socket closure supplies another wake"
        );
        let delay = client
            .recovery_wait_at(Duration::ZERO)
            .unwrap_or_else(|| panic!("wake"));
        assert_eq!(delay, Duration::from_millis(250));
        client.pump_at(delay.saturating_sub(Duration::from_millis(1)))?;
        assert_eq!(client.peer_mut().attempts, attempts);
        client.pump_at(delay)?;
        assert!(client.peer_mut().attempts > attempts && client.stream_state().is_live());
        assert_eq!(client.recovery_wait_at(delay), None);
        assert!(client
            .view()
            .is_some_and(|v| v.slices.iter().any(|s| s.text.contains("recovered reply"))));
    }
    Ok(())
}

/// A replacement service that no longer has the selected Session answers its
/// snapshot 404 once: the Session is forgotten instead of re-read forever.
#[test]
fn a_session_the_service_lost_is_forgotten_after_one_not_found(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut client = super::client();
    let session = client.create_session()?;
    super::prove(&mut client);
    let delete = WireRequest::new(
        Operation::Session(SessionOperation::Delete),
        Some(&session),
        None,
    )?;
    client.connection.call(&delete)?;
    client.peer_mut().set_fault(Fault::CloseStream);
    let mut not_found = 0;
    for _ in 0..16 {
        match client.pump() {
            Err(
                ClientError::Status { status: 404, .. } | ClientError::Refused { status: 404, .. },
            ) => not_found += 1,
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
    }
    assert_eq!(not_found, 1, "the lost Session was read more than once");
    assert_eq!(client.selected(), None);
    assert!(client.sessions().iter().all(|row| row.id != session));
    Ok(())
}

#[test]
fn in_flight_snapshot_is_cancelled_on_stream_end_and_replace() -> Result<(), ClientError> {
    let mut inner = ContractDouble::new();
    let session = seed(&mut inner, "race");
    let mut peer = RecoveryPeer::new(inner, true);
    peer.hold_snapshot = true;
    let mut client = Client::new(peer, Bounds::PRODUCTION);
    client.selected = Some(session);
    client.request_history();
    client.pump_at(Duration::ZERO)?;
    assert!(
        client.stream.positions.proven
            && client.recovery.history.as_ref().is_some_and(|h| h.pending)
    );
    client.peer_mut().subscribed = false;
    client.peer_mut().inner.set_fault(Fault::CloseStream);
    client.pump_at(Duration::from_millis(10))?;
    client.pump_at(Duration::from_millis(20))?;
    assert!(
        !client.stream.positions.proven
            && client.peer_mut().cancellations == 1
            && client.peer_mut().polls == 0
    );
    client.peer_mut().inner.set_fault(Fault::None);
    client.peer_mut().inner.resubscribe();
    client.pump_at(Duration::from_millis(30))?;
    assert!(
        client.stream.positions.proven
            && client.recovery.history.as_ref().is_some_and(|h| h.pending)
    );
    client.stream_replaced();
    assert!(
        !client.stream.positions.proven
            && client.peer_mut().cancellations == 2
            && client.recovery.history.as_ref().is_some_and(|h| !h.pending)
    );
    Ok(())
}
