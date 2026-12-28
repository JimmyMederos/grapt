//! Read-only operator accounting from durable session facts.
pub mod pricing;
mod report;
mod totals;
use grapt_session::history::{accounting::AccountingError, SessionHistoryStore};
use grapt_store::{log::LogError, read_snapshot::ReadSnapshotError};
use grapt_types::SessionId;
use pricing::{PriceError, PricePolicy};
pub use report::{report, AccountingReport, ReportError};
use std::io::{Read, Write};
use std::path::Path;

const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum AccountingCommandError {
    #[error("invalid accounting Session identity")]
    SessionId(#[source] grapt_types::IdError),
    #[error("accounting database is absent")]
    DatabaseAbsent(#[source] std::io::Error),
    #[error("accounting database is unreadable")]
    DatabaseUnreadable(#[source] std::io::Error),
    #[error("accounting database is not a regular file")]
    DatabaseNotFile,
    #[error("accounting read-only database open failed: {0}")]
    Open(#[source] LogError),
    #[error("{0}")]
    Snapshot(#[from] ReadSnapshotError),
    #[error("{0}")]
    Accounting(#[from] AccountingError),
    #[error("price policy is absent")]
    PolicyAbsent(#[source] std::io::Error),
    #[error("price policy is unreadable")]
    PolicyUnreadable(#[source] std::io::Error),
    #[error("price policy must be a regular file")]
    PolicyNotFile,
    #[error("price policy metadata unreadable")]
    PolicyMetadata(#[source] std::io::Error),
    #[error("price policy read failed")]
    PolicyRead(#[source] std::io::Error),
    #[error("{0}")]
    Policy(#[source] PriceError),
    #[error("{0}")]
    PinnedPolicy(#[source] &'static PriceError),
    #[error("{0}")]
    Report(#[source] ReportError),
    #[error("accounting output exceeds 16 MiB or cannot be encoded")]
    Output(#[source] serde_json::Error),
    #[error("accounting output encoding failed")]
    Encoding(#[source] std::string::FromUtf8Error),
}

/// No startup, writer election, credentials, migration or provider operation.
pub fn run(
    service: &Path,
    session: &str,
    price_path: Option<&Path>,
    artifacts: Option<grapt_store::artifact::FilesystemArtifactStore>,
) -> Result<String, AccountingCommandError> {
    let session = session
        .parse::<SessionId>()
        .map_err(AccountingCommandError::SessionId)?;
    let prices = price_path.map(read_policy).transpose()?;
    let pinned_digest = pricing::pinned_digest();
    let path = service.join("database.sqlite3");
    let metadata = std::fs::metadata(&path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => AccountingCommandError::DatabaseAbsent(error),
        _ => AccountingCommandError::DatabaseUnreadable(error),
    })?;
    if !metadata.is_file() {
        return Err(AccountingCommandError::DatabaseNotFile);
    }
    let log = grapt_store::EventLog::open_read_only(&path).map_err(AccountingCommandError::Open)?;
    let (snapshot, compaction_eval) = log.read_snapshot(|source| {
        let snapshot = SessionHistoryStore::accounting_snapshot(source, &session)?;
        let compaction_eval =
            SessionHistoryStore::compaction_eval(source, &session, &snapshot, artifacts)?;
        Ok::<_, AccountingError>((snapshot, compaction_eval))
    })??;
    let report = report(
        snapshot,
        Some(&compaction_eval),
        Some(match prices.as_ref() {
            Some((policy, digest)) => (policy, digest.as_str()),
            None => (
                pricing::pinned().map_err(AccountingCommandError::PinnedPolicy)?,
                pinned_digest.as_str(),
            ),
        }),
    )
    .map_err(AccountingCommandError::Report)?;
    let mut output = BoundedOutput(Vec::new());
    serde_json::to_writer(&mut output, &report).map_err(AccountingCommandError::Output)?;
    String::from_utf8(output.0).map_err(AccountingCommandError::Encoding)
}

fn policy_open_error(error: std::io::Error) -> AccountingCommandError {
    match error.kind() {
        std::io::ErrorKind::NotFound => AccountingCommandError::PolicyAbsent(error),
        _ => AccountingCommandError::PolicyUnreadable(error),
    }
}

fn read_policy(path: &Path) -> Result<(PricePolicy, String), AccountingCommandError> {
    let metadata = std::fs::metadata(path).map_err(policy_open_error)?;
    // Checked before opening: opening a FIFO would block on its absent writer.
    if !metadata.is_file() {
        return Err(AccountingCommandError::PolicyNotFile);
    }
    let file = std::fs::File::open(path).map_err(policy_open_error)?;
    // Checked again on the opened handle: the path may have been swapped.
    if !file
        .metadata()
        .map_err(AccountingCommandError::PolicyMetadata)?
        .is_file()
    {
        return Err(AccountingCommandError::PolicyNotFile);
    }
    let mut bytes = Vec::new();
    file.take(pricing::MAX_POLICY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(AccountingCommandError::PolicyRead)?;
    let policy = PricePolicy::decode(&bytes).map_err(AccountingCommandError::Policy)?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
    let digest = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    Ok((policy, digest))
}

struct BoundedOutput(Vec<u8>);
impl Write for BoundedOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_OUTPUT_BYTES - self.0.len() {
            return Err(std::io::Error::other("accounting output byte bound"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn usage_accounting_refuses_a_real_sqlite_schema_error_with_its_source(
    ) -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        rusqlite::Connection::open(root.path().join("database.sqlite3"))?.execute_batch(
            "CREATE TABLE provider_attempt_coverage (session_id TEXT PRIMARY KEY);",
        )?;
        let error = run(root.path(), "ses_usage_source", None, None)
            .err()
            .ok_or("accepted bad ledger")?;
        let accounting = error
            .source()
            .and_then(|cause| cause.downcast_ref::<AccountingError>());
        assert!(matches!(accounting, Some(AccountingError::StoreLedger(_))));
        let sqlite = accounting
            .and_then(Error::source)
            .and_then(Error::source)
            .and_then(Error::source);
        assert!(sqlite.is_some_and(|cause| cause.is::<rusqlite::Error>()));
        assert_eq!(
            error.to_string(),
            accounting.ok_or("missing accounting source")?.to_string()
        );
        Ok(())
    }

    #[test]
    fn lua_output_bound_refuses_before_allocating_over_limit() {
        let mut output = BoundedOutput(Vec::new());
        assert!(output.write_all(&vec![b'x'; MAX_OUTPUT_BYTES]).is_ok());
        assert!(output.write_all(b"x").is_err(), "output bound survived");
        assert_eq!(output.0.len(), MAX_OUTPUT_BYTES);
    }
}
