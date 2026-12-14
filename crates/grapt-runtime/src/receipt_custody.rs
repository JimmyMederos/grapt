//! Durable attempt receipt custody: the ledger the production attempt source
//! fills at reserve, and the settlement half the Step-terminal transaction
//! drains, so a receipt settles before its custody is released.

use std::sync::{Arc, Mutex, MutexGuard};

use grapt_provider::AttemptCustody;
use grapt_store::{AttemptRecordCeiling, EventStore, GovernedTransaction, WriteError};
use grapt_types::{PhysicalAttemptId, SettledMarker, Timestamp};

/// One reserved attempt's custody, held from reserve until its receipt settles.
pub(crate) struct CustodyEntry {
    pub(crate) attempt: PhysicalAttemptId,
    custody: AttemptCustody,
}

/// The custody ledger the source fills at reserve and the settlement owner
/// drains at the Step-terminal commit, pairing "receipt reserved" with "custody
/// held": an entry exists exactly while a durable receipt awaits its terminal,
/// and its custody is released only after the settling commit.
#[derive(Clone)]
pub struct AttemptCustodyLedger {
    entries: Arc<Mutex<Vec<CustodyEntry>>>,
}

impl core::fmt::Debug for AttemptCustodyLedger {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let held = match self.entries.lock() {
            Ok(entries) => entries.len(),
            Err(poisoned) => poisoned.into_inner().len(),
        };
        f.debug_struct("AttemptCustodyLedger")
            .field("held", &held)
            .finish()
    }
}

impl AttemptCustodyLedger {
    pub(crate) fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Vec<CustodyEntry>> {
        match self.entries.lock() {
            Ok(entries) => entries,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub(crate) fn hold(&self, attempt: PhysicalAttemptId, custody: AttemptCustody) {
        self.lock().push(CustodyEntry { attempt, custody });
    }

    /// Drop the custody of an attempt whose admission committed nothing.
    pub(crate) fn forget(&self, attempt: &PhysicalAttemptId) {
        self.lock().retain(|entry| &entry.attempt != attempt);
    }

    /// How many custodies are currently held. Witness surface.
    pub fn held(&self) -> usize {
        self.lock().len()
    }
}

/// The settlement owner's half of the ledger: settle every held receipt inside
/// the Step-terminal transaction, then release custody after that commit.
#[derive(Debug, Clone)]
pub struct ProviderReceiptSettlement {
    ledger: AttemptCustodyLedger,
    ceiling: AttemptRecordCeiling,
}

impl ProviderReceiptSettlement {
    pub(crate) fn new(ledger: AttemptCustodyLedger, ceiling: AttemptRecordCeiling) -> Self {
        Self { ledger, ceiling }
    }

    /// The ledger's shared entries, observed weakly: a witness that custody
    /// outlives a dropped terminal caller until the settling commit.
    #[cfg(test)]
    pub(crate) fn custody_witness(&self) -> std::sync::Weak<Mutex<Vec<CustodyEntry>>> {
        Arc::downgrade(&self.ledger.entries)
    }

    /// Settle every held attempt's durable receipt INSIDE `tx`, the transaction
    /// carrying the Step terminal append. Returns the attempts settled, which
    /// the caller reports to [`Self::release`] only after the commit. Custody
    /// stays in the ledger across this call on purpose: if the commit fails the
    /// receipts are unsettled and the custody is still held, which is true.
    pub(crate) fn settle_within(
        &self,
        tx: &GovernedTransaction<'_>,
        writer: grapt_store::FencedWriter,
        settled_at_ms: i64,
    ) -> Result<Vec<PhysicalAttemptId>, WriteError> {
        let _settle = tx.timing_span(grapt_types::timing::TimingStage::ReceiptSettle);
        let entries = self.ledger.lock();
        let mut settled = Vec::with_capacity(entries.len());
        for entry in entries.iter() {
            // Custody must cover the attempt whose receipt is settled: the
            // pairing made at reserve is re-asserted here, so a ledger holding
            // a foreign custody refuses rather than settling against it.
            debug_assert_eq!(entry.custody.attempt(), &entry.attempt);
            EventStore::settle_attempt_ordinary_terminal_within(
                tx,
                &entry.attempt,
                writer,
                self.ceiling,
                SettledMarker::new(Timestamp::from_millis(settled_at_ms)),
            )?;
            settled.push(entry.attempt.clone());
        }
        Ok(settled)
    }

    /// Drop the custody of every settled attempt. Called only after the
    /// settling transaction committed — this is "settles before release".
    pub(crate) fn release(&self, settled: &[PhysicalAttemptId]) {
        let mut entries = self.ledger.lock();
        entries.retain(|entry| !settled.contains(&entry.attempt));
    }
}
