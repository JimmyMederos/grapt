//! One background request lane of the in-process connection: a request the
//! host serves while the caller keeps polling, under the same allowance a
//! socket's lane spends.
use std::time::Duration;

use grapt_api::LocalPending;

use crate::allowance::{self, Allowance, Limit};
use crate::transport::{TransportError, WireResponse};

#[derive(Debug)]
pub(super) struct Lane {
    pending: LocalPending,
    allowance: Allowance,
}

impl Lane {
    pub(super) fn new(pending: LocalPending, limit: Limit, startup_active: Duration) -> Self {
        Self {
            pending,
            allowance: Allowance::of(limit, startup_active),
        }
    }

    pub(super) fn human_wait(&mut self, waiting: bool) {
        self.allowance.human_wait(waiting);
    }

    /// The answer once it arrives; an expired allowance abandons the request.
    fn poll(&mut self) -> Result<Option<WireResponse>, TransportError> {
        if self.allowance.expired() {
            return Err(allowance::elapsed());
        }
        match self.pending.try_take() {
            None => Ok(None),
            Some(Ok(reply)) => Ok(Some(WireResponse {
                status: reply.status,
                body: reply.body,
            })),
            Some(Err(error)) => Err(super::failure(error)),
        }
    }
}

/// Poll `lane`, retiring it once it has answered or failed. An empty lane
/// has nothing to report.
pub(super) fn poll(lane: &mut Option<Lane>) -> Result<Option<WireResponse>, TransportError> {
    let result = lane.as_mut().ok_or(TransportError::NotConnected)?.poll();
    if !matches!(result, Ok(None)) {
        // Dropping the request abandons it on the host.
        *lane = None;
    }
    result
}
