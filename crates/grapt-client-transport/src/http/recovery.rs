//! Recovery uses the same HTTP codec with one pending subscription and one
//! pending read. No thread, runtime, or unbounded request queue is introduced.

use super::*;

#[derive(Debug)]
pub(super) struct SubscriptionAttempt {
    health: bool,
    request: pending::PendingHttp,
}

impl HttpConnection {
    /// The subscribe request for the Sessions this window watches now.
    pub(super) fn subscribe_request(&self) -> Result<WireRequest, TransportError> {
        crate::subscription::request(&self.watched)
    }

    pub(super) fn start_pending(
        &self,
        request: &WireRequest,
        subscription: bool,
    ) -> Result<pending::PendingHttp, TransportError> {
        self.require_product_identity()?;
        let pending = self.start_pending_parts(
            request.operation().method(),
            request.path(),
            request.query(),
            request.body(),
            self.bounds.max_response_bytes,
            subscription,
        )?;
        Ok(pending.with_allowance(crate::allowance::Allowance::of(
            crate::allowance::read(request.operation()),
            self.startup_active_allowance,
        )))
    }

    fn start_pending_parts(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<&[u8]>,
        bound: usize,
        subscription: bool,
    ) -> Result<pending::PendingHttp, TransportError> {
        // std has no safe nonblocking connect constructor. Its only blocking
        // slice is capped at the existing 50ms stream connection allowance.
        let socket = TcpStream::connect_timeout(&self.address, STREAM_CONNECT_TIMEOUT)
            .map_err(|error| TransportError::from_io("connect", error))?;
        let mut encoded = Vec::new();
        self.write_request(&mut encoded, method, path, query, body)?;
        pending::PendingHttp::new(
            socket,
            encoded,
            if subscription {
                self.bounds
                    .max_frame_bytes
                    .max(grapt_api::u3a::MAX_POSITIONED_FRAME_BYTES)
            } else {
                bound
            },
            subscription,
        )
    }

    pub(super) fn start_reconnect(&mut self) -> Result<Option<bool>, TransportError> {
        self.retire_socket();
        self.reader = SseReader::new(self.bounds);
        // This attempt reports its own outcome, never an earlier refusal.
        self.refusal = None;
        let health = self.expected_product.is_some();
        self.identity_pending = health;
        let pending = if health {
            self.start_pending_parts(
                Method::Get,
                grapt_api::PRODUCT_HEALTH_PATH,
                &[],
                None,
                4_096,
                false,
            )?
        } else {
            self.start_pending(&self.subscribe_request()?, true)?
        };
        self.subscription_attempt = Some(SubscriptionAttempt {
            health,
            request: pending,
        });
        self.advance_reconnect()
    }

    pub(super) fn advance_reconnect(&mut self) -> Result<Option<bool>, TransportError> {
        let Some(attempt) = self.subscription_attempt.as_mut() else {
            return Ok(Some(self.subscribed()));
        };
        let response = match attempt.request.poll() {
            Ok(None) => return Ok(None),
            Ok(Some(response)) => response,
            Err(error) => {
                self.subscription_attempt = None;
                return Err(error);
            }
        };
        let Some(attempt) = self.subscription_attempt.take() else {
            return Err(TransportError::NotConnected);
        };
        if attempt.health {
            if let Some(expected) = &self.expected_product {
                crate::product::recheck(expected, response)?;
            }
            self.identity_pending = false;
            // The identity check may have taken a while, and the window could
            // have switched Session meanwhile. Build the request from the
            // Session watched at this moment, so the subscription that opens is
            // the one the caller last selected.
            let request = self.subscribe_request()?;
            self.subscription_attempt = Some(SubscriptionAttempt {
                health: false,
                request: self.start_pending(&request, true)?,
            });
            return Ok(None);
        }
        if !response.is_success() {
            return Err(crate::subscription::refusal(response.status));
        }
        self.reader = crate::subscription::reader(self.bounds);
        self.stream_binding = Some(self.binding_for());
        let (stream, framing) = attempt.request.into_stream();
        let framing = framing.ok_or(TransportError::NotConnected)?;
        self.push_stream_body(&response.body)?;
        self.install_stream(stream, framing);
        Ok(Some(true))
    }
}
