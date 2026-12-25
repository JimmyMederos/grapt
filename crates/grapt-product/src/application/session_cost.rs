//! Session cost is a bounded read projection; no estimated bill is persisted.
use super::{application_read::ApplicationRead, ServerApplication, SessionId};
use grapt_connections::catalog::pricing::{CatalogPrice, PriceUsage};
use grapt_engine::{cache_accounting::CostTruth, usage_accounting::pricing};
use grapt_session::history::{
    accounting::{AccountingAttempt, AccountingError, AccountingOperation, AccountingSnapshot},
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
    #[error("the service has no read-only reader for accounting")]
    NoReader,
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
        .store
        .readers
        .as_ref()
        .filter(|_| application.is_lent())
    {
        // Accounting needs a read-only snapshot, which the writer is not. A
        // committed write's acknowledgment takes a reader only if one is free
        // now: it never waits on reader capacity, and its cost is then unknown.
        let read = pool.checkout_within(|| std::time::Duration::ZERO)?;
        return leased(read, session);
    }
    snapshot(application.inbox().store_mut(), session)
}

/// How long a caller holding the writer waits for a free reader; past it the
/// accounting is unknown rather than the writer stalled behind readers.
const POOLED_READ_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

/// The accounting of each of `sessions` on one pooled reader, for a caller
/// that holds the writer: the writer is never a read-only snapshot.
pub(crate) fn pooled_accounting(
    application: &ServerApplication,
    sessions: &[SessionId],
) -> Result<Vec<AccountingSnapshot>, CostAccountingError> {
    let pool = application
        .store
        .readers
        .as_ref()
        .ok_or(CostAccountingError::NoReader)?;
    let mut read = pool.checkout_within(|| POOLED_READ_WAIT)?;
    let result = sessions
        .iter()
        .map(|session| snapshot(read.store_mut(), session))
        .collect();
    settle(read, result)
}

fn leased(
    mut read: grapt_store::read_pool::ReadLease,
    session: &SessionId,
) -> Result<AccountingSnapshot, CostAccountingError> {
    let result = snapshot(read.store_mut(), session);
    settle(read, result)
}

/// A read that produced no value closes its reader instead of idling a
/// connection that may no longer reach the database; only a completed read
/// recycles. Same rule as the other read paths.
fn settle<T>(
    read: grapt_store::read_pool::ReadLease,
    result: Result<T, CostAccountingError>,
) -> Result<T, CostAccountingError> {
    if result.is_err() {
        read.discard();
        return result;
    }
    read.finish()?;
    result
}

fn snapshot(
    store: &mut EventStore,
    session: &SessionId,
) -> Result<AccountingSnapshot, CostAccountingError> {
    let source = store.pooled_read_snapshot()?;
    Ok(SessionHistoryStore::accounting_snapshot(&source, session)?)
}

#[derive(Debug, thiserror::Error)]
enum CostEstimateError {
    #[error("{0}")]
    Pricing(#[from] pricing::PriceError),
    #[error("{0}")]
    Overflow(#[from] grapt_types::MoneyError),
}

fn estimate(
    application: &ServerApplication,
    snapshot: &AccountingSnapshot,
) -> Result<Map<String, Value>, CostEstimateError> {
    if application.catalog_snapshot().inventory.is_none() {
        return Ok(wire(None, "unavailable"));
    }
    let mut total = MoneyUsd::ZERO;
    let mut priced = 0;
    let mut complete = snapshot.enumeration_complete && snapshot.operational_coverage_complete;
    for attempt in &snapshot.attempts {
        match attempt_cost(application, attempt)? {
            Some(amount) => {
                total = total.checked_add(amount)?;
                priced += 1;
            }
            None => complete = false,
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

/// One attempt's catalog API estimate, or `None` when it cannot be priced:
/// no catalog, no selection, a subscription account, no terminal usage, or
/// a model the catalog does not price.
pub(crate) fn attempt_cost(
    application: &ServerApplication,
    attempt: &AccountingAttempt,
) -> Result<Option<MoneyUsd>, pricing::PriceError> {
    let catalog = application.catalog_snapshot();
    let Some(inventory) = &catalog.inventory else {
        return Ok(None);
    };
    let Some(selection) = &attempt.selection else {
        return Ok(None);
    };
    // Catalog API rates cannot become subscription charges. Match the
    // actual configured account, including non-default selected providers.
    if catalog
        .protocols
        .get(selection.provider())
        .is_none_or(|family| *family == grapt_provider::ProtocolFamily::ChatGptCodex)
        || !attempt.terminal_observed
    {
        return Ok(None);
    }
    if attempt.unbilled && matches!(attempt.operation, AccountingOperation::CacheRefresh { .. }) {
        return Ok(Some(MoneyUsd::ZERO));
    }
    if !pricing::final_usage(&attempt.usage) {
        return Ok(None);
    }
    let provider = selection.provider().as_str();
    let model_id = selection.model().as_str();
    if let Some(model) = inventory
        .available()
        .iter()
        .find(|model| model.provider() == selection.provider() && model.id() == selection.model())
    {
        if let (CostTruth::Estimated { amount, .. }, _) =
            pricing::catalog_cost(provider, model_id, model.metadata(), &attempt.usage)?
        {
            return Ok(Some(amount));
        }
        // If the profile's inventory record omitted cost, check the refreshed
        // models.dev cache (without overriding it with the bundled snapshot).
        if let Some(raw) = catalog
            .cached_catalog
            .as_deref()
            .and_then(|cached| cached.models(provider))
            .and_then(|models| models.get(model_id))
        {
            if let Ok(record) = serde_json::from_str::<Value>(raw.get()) {
                if let Ok(price) = CatalogPrice::from_model_record(provider, &record, None) {
                    if let Some(counts) = reconciled_price_usage(&attempt.usage) {
                        return Ok(price.estimate(counts).ok());
                    }
                }
            }
        }
        return Ok(None);
    }
    let Ok(price) =
        CatalogPrice::lookup(catalog.cached_catalog.as_deref(), provider, model_id, None)
    else {
        return Ok(None);
    };
    let Some(counts) = reconciled_price_usage(&attempt.usage) else {
        return Ok(None);
    };
    Ok(price.estimate(counts).ok())
}

/// Convert reconciled terminal usage into disjoint [`PriceUsage`] coordinates
/// for [`CatalogPrice::estimate`].
pub(crate) fn reconciled_price_usage(usage: &grapt_types::ReconciledUsage) -> Option<PriceUsage> {
    let fresh_input = usage.input_fresh()?.count().value();
    let cache_read = usage.cache_read()?.count().value();
    let cache_write_total = usage.cache_write()?.count().value();
    let output = usage.output()?.count().value();
    let inclusive_input = match usage.input_total() {
        Some(field) => field.count().value(),
        None => fresh_input
            .checked_add(cache_read)?
            .checked_add(cache_write_total)?,
    };
    let w5 = usage.cache_write_5m().map_or(0, |f| f.count().value());
    let w1 = usage.cache_write_1h().map_or(0, |f| f.count().value());
    if w5.checked_add(w1)? > cache_write_total {
        return None;
    }
    Some(PriceUsage {
        inclusive_input,
        fresh_input,
        cache_read,
        cache_write: cache_write_total - w1,
        cache_write_1h: w1,
        output,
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
