//! At most one wake per durable followup in this process. A followup's wake
//! holds its claim until its drive ends; a second claimant gets none.
use grapt_types::MessageId;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

/// Claims are bounded by the wakes that hold them, each of which holds a
/// prompt reservation.
#[derive(Debug, Default)]
pub(super) struct FollowupWakes(Arc<Mutex<HashSet<MessageId>>>);

impl FollowupWakes {
    pub(super) fn claim(&self, message: &MessageId) -> Option<FollowupWakeClaim> {
        let mut claimed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        claimed.insert(message.clone()).then(|| FollowupWakeClaim {
            claims: Arc::clone(&self.0),
            message: message.clone(),
        })
    }
}

/// The one wake a followup may have; released when dropped.
#[derive(Debug)]
pub(in crate::dogfood) struct FollowupWakeClaim {
    claims: Arc<Mutex<HashSet<MessageId>>>,
    message: MessageId,
}

impl Drop for FollowupWakeClaim {
    fn drop(&mut self) {
        self.claims
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.message);
    }
}
