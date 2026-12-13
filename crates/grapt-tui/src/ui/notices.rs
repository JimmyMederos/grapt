//! The notice line and the safety receipts waiting behind an occupied
//! screen. A receipt for a confirmed effect is retired by leaving its
//! Session or by seeing a newer confirmed effect; the queue is bounded, so
//! a screen that never frees cannot grow it.

use grapt_client::wire::SessionWireId;
use std::collections::VecDeque;

/// How many deferred receipts may wait at once; beyond the bound the oldest
/// is dropped.
const DEFERRED_RECEIPT_BOUND: usize = 8;

#[derive(Default)]
pub struct Notices {
    pub command_notice: Option<String>,
    /// The notice describes a result in the Session it was shown for, so a
    /// switch retires it; a service warning stays until the user reads it.
    session_notice: bool,
    /// At most one bounded safety result for a Session no longer shown.
    deferred_safety: Option<(String, Vec<String>)>,
    /// Safety details waiting for the screen to free up, oldest first.
    deferred_receipts: VecDeque<DeferredReceipt>,
    /// Arrival stamp of the newest deferred receipt.
    receipt_seq: u64,
    /// The newest confirmed-effect receipt the user has seen; queued
    /// receipts at or below it are stale and never resurface behind it.
    receipts_seen: u64,
}

struct DeferredReceipt {
    confirmation: Option<ReceiptConfirmation>,
    notice: String,
    rows: Vec<String>,
}

struct ReceiptConfirmation {
    session: Option<SessionWireId>,
    seq: u64,
}

impl Notices {
    /// A status-only warning, not tied to the Session shown.
    pub fn service(&mut self, notice: String) {
        self.command_notice = Some(notice);
        self.session_notice = false;
    }

    /// The user read the notice line; true when one was shown.
    pub fn dismiss(&mut self) -> bool {
        self.command_notice.take().is_some()
    }

    /// A result's notice, retired when its Session is left.
    pub(super) fn session(&mut self, notice: String) {
        self.command_notice = Some(notice);
        self.session_notice = true;
    }

    pub(super) fn defer_safety(&mut self, notice: String, rows: Vec<String>) {
        self.deferred_safety = Some((notice, rows));
    }

    pub(super) fn take_safety(&mut self) -> Option<(String, Vec<String>)> {
        self.deferred_safety.take()
    }

    /// Queue a detail until the screen frees; a confirmed effect is stamped
    /// so a newer one seen meanwhile retires it.
    pub(super) fn queue(
        &mut self,
        notice: String,
        rows: Vec<String>,
        confirmed: Option<Option<SessionWireId>>,
    ) {
        let confirmation = confirmed.map(|session| {
            self.receipt_seq += 1;
            ReceiptConfirmation {
                session,
                seq: self.receipt_seq,
            }
        });
        if self.deferred_receipts.len() == DEFERRED_RECEIPT_BOUND {
            self.deferred_receipts.pop_front();
        }
        self.deferred_receipts.push_back(DeferredReceipt {
            confirmation,
            notice,
            rows,
        });
    }

    /// Drop receipts for another Session or older than one already seen.
    pub(super) fn retire_stale(&mut self, active: Option<&SessionWireId>) {
        let seen = self.receipts_seen;
        self.deferred_receipts.retain(|receipt| {
            receipt.confirmation.as_ref().is_none_or(|confirmation| {
                confirmation.session.as_ref() == active && confirmation.seq > seen
            })
        });
    }

    /// The oldest waiting receipt, now seen.
    pub(super) fn next_receipt(&mut self) -> Option<(String, Vec<String>)> {
        let receipt = self.deferred_receipts.pop_front()?;
        if let Some(confirmation) = receipt.confirmation {
            self.receipts_seen = confirmation.seq;
        }
        Some((receipt.notice, receipt.rows))
    }

    /// The user saw a newer confirmed effect than any queued.
    pub(super) fn seen_all(&mut self) {
        self.receipts_seen = self.receipt_seq;
    }

    /// Leaving for `selected` keeps only its receipts and retires a result's
    /// notice; a service warning stays.
    pub(super) fn leave_session(&mut self, selected: Option<&SessionWireId>) {
        self.deferred_receipts.retain(|receipt| {
            receipt
                .confirmation
                .as_ref()
                .is_none_or(|confirmation| confirmation.session.as_ref() == selected)
        });
        if std::mem::take(&mut self.session_notice) {
            self.command_notice = None;
        }
    }
}
