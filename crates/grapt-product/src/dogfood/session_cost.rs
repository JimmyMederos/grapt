//! Session cost is a bounded read projection; no estimated bill is persisted.
use super::{application_read::ApplicationRead, ServerApplication, SessionId};
use crate::{cache_accounting::CostTruth, usage_accounting::pricing};
use grapt_session::history::{
    accounting::{AccountingError, AccountingSnapshot},
    SessionHistoryStore,
};
use grapt_store::{read_pool::ReadPoolError, read_snapshot::ReadSnapshotError, EventStore};
use grapt_types::MoneyUsd;
use serde_json::{json, Map, Value};

fn wire(amount: Option<MoneyUsd>, status: &str) -> Map<String, Value> {
    let mut fields = Map::from_iter([("costStatus".into(), json!(status))]);
    if let Some(amount) = amount {
        fields.insert("cost".into(), json!(amount.amount()));
    }
    fields
}

pub(crate) fn project(
    application: &ServerApplication,
    snapshot: Option<&AccountingSnapshot>,
    metrics_complete: bool,
) -> Map<String, Value> {
    if !metrics_complete {
        return wire(None, "unavailable");
    }
    // This uses the existing accounting snapshot and its read-only capability,
    // including retries, summaries and inherited Physical Attempt deduplication.
    let Some(snapshot) = snapshot else {
        return wire(None, "unreadable");
    };
    match estimate(application, snapshot) {
        Ok(fields) => fields,
        // An unavailable cost must not hide an otherwise readable Session.
        // It also must not become a zero or a complete estimate.
        Err(_) => wire(None, "unreadable"),
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CostAccountingError {
    #[error("{0}")]
    Reader(#[from] ReadPoolError),
    #[error("{0}")]
    Snapshot(#[from] ReadSnapshotError),
    #[error("{0}")]
    Accounting(#[from] AccountingError),
}

pub(crate) fn accounting(
    application: &ApplicationRead<'_, '_>,
    session: &SessionId,
) -> Result<AccountingSnapshot, CostAccountingError> {
    if let Some(pool) = application
        .app()
        .readers
        .as_ref()
        .filter(|_| application.is_lent())
    {
        // Accounting needs a read-only snapshot, which the writer is not. A
        // committed write's acknowledgment takes a reader only if one is free
        // now: it never waits on reader capacity, and its cost is then unknown.
        let mut read = pool.checkout_within(|| std::time::Duration::ZERO)?;
        let result = snapshot(read.store_mut(), session);
        // A read that produced no value closes its reader instead of idling a
        // connection that may no longer reach the database; only a completed
        // read recycles. Same rule as the other read paths.
        if result.is_err() {
            read.discard();
            return result;
        }
        read.finish()?;
        return result;
    }
    snapshot(application.inbox().store_mut(), session)
}

fn snapshot(
    store: &mut EventStore,
    session: &SessionId,
) -> Result<AccountingSnapshot, CostAccountingError> {
    let source = store.pooled_read_snapshot()?;
    Ok(SessionHistoryStore::accounting_snapshot(&source, session)?)
}

fn estimate(
    application: &ServerApplication,
    snapshot: &AccountingSnapshot,
) -> Result<Map<String, Value>, String> {
    let Some(inventory) = &application.catalog_snapshot().inventory else {
        return Ok(wire(None, "unavailable"));
    };
    let mut total = MoneyUsd::ZERO;
    let mut priced = 0;
    let mut complete = snapshot.enumeration_complete && snapshot.operational_coverage_complete;
    for attempt in &snapshot.attempts {
        let Some(selection) = &attempt.selection else {
            complete = false;
            continue;
        };
        // Catalog API rates cannot become subscription charges. Match the
        // actual configured account, including non-default selected providers.
        if application
            .catalog_snapshot()
            .protocols
            .get(selection.provider())
            .is_none_or(|family| *family == grapt_provider::ProtocolFamily::ChatGptCodex)
            || !attempt.terminal_observed
            || !pricing::final_usage(&attempt.usage)
        {
            complete = false;
            continue;
        }
        let Some(model) = inventory.available().iter().find(|model| {
            model.provider() == selection.provider() && model.id() == selection.model()
        }) else {
            complete = false;
            continue;
        };
        match pricing::catalog_cost(
            selection.provider().as_str(),
            selection.model().as_str(),
            model.metadata(),
            &attempt.usage,
        )? {
            (CostTruth::Estimated { amount, .. }, _) => {
                total = total
                    .checked_add(amount)
                    .map_err(|error| error.to_string())?;
                priced += 1;
            }
            _ => complete = false,
        }
    }
    Ok(if priced == 0 {
        wire(None, "unavailable")
    } else {
        wire(
            Some(total),
            if complete {
                "catalog-api-estimate"
            } else {
                "catalog-api-subtotal"
            },
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_store::provider_attempt_accounting::AttemptAccountingError;
    use std::error::Error;

    #[test]
    fn session_cost_preserves_snapshot_ledger_and_sqlite_sources() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("database.sqlite3");
        let session = "ses_cost_source".parse()?;
        let mut writer = EventStore::open(&path, "cost-test")?;
        let error = snapshot(&mut writer, &session)
            .err()
            .ok_or("accepted writer")?;
        assert!(matches!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<ReadSnapshotError>()),
            Some(ReadSnapshotError::NotReadOnly)
        ));

        rusqlite::Connection::open(&path)?.execute_batch(
            "DROP TABLE IF EXISTS provider_attempt_coverage;
             CREATE TABLE provider_attempt_coverage (session_id TEXT PRIMARY KEY);",
        )?;
        let pool = writer.read_pool()?.ok_or("expected a WAL reader pool")?;
        let mut read = pool.checkout()?;
        let error = snapshot(read.store_mut(), &session)
            .err()
            .ok_or("accepted bad ledger")?;
        let accounting = error
            .source()
            .and_then(|cause| cause.downcast_ref::<AccountingError>());
        let ledger = accounting
            .and_then(Error::source)
            .and_then(|cause| cause.downcast_ref::<AttemptAccountingError>());
        let sqlite = ledger.and_then(Error::source).and_then(Error::source);
        let sqlite = sqlite
            .and_then(|cause| cause.downcast_ref::<rusqlite::Error>())
            .ok_or("missing SQLite source")?;
        assert_eq!(error.to_string(), sqlite.to_string());
        read.discard();
        Ok(())
    }
}
