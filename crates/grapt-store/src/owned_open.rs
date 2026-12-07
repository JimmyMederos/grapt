//! Owned-open authority, receipt, and typed refusal vocabulary.
//!
//! Kept in a leaf module above `migration` and `write_error` so `EventStore`'s
//! `open_owned*` methods can name these types without cycling back into `write`.

use crate::persistence::migration_contract::MigrationError;
use crate::persistence::migration_engine::preflight::{
    MigrationPlan, Obstruction, StoreReadiness, Unreadable,
};
use crate::persistence::migration_engine::MigrationOutcome;
use crate::persistence::write_error::WriteError;

/// Explicit authority for one exact read-only observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnedOpenAuthority {
    OpenReady,
    Initialize,
    Migrate(MigrationPlan),
}

#[derive(Debug, PartialEq, Eq)]
pub enum OwnedOpenReceipt {
    OpenedReady,
    Initialized(MigrationOutcome),
    Migrated {
        authorized: MigrationPlan,
        migration: MigrationOutcome,
    },
    /// The classified hot rollback journal was rolled back through a
    /// bounded writable connection before the store opened. `slow` says the
    /// post-recovery page walk spent its budget, so the store opened without a
    /// finished check: the run proceeds and the slow check is surfaced.
    RecoveredHotJournal {
        slow: bool,
    },
}

/// Typed refusal; unreadable, corrupt, absent, stale, and migration debt never collapse.
#[derive(Debug, thiserror::Error)]
pub enum OwnedOpenError {
    #[error("store path is unreadable: {0:?}")]
    Unreadable(Box<Unreadable>),
    #[error("store is quarantined or corrupt: {0:?}")]
    QuarantinedOrCorrupt(Box<Obstruction>),
    #[error(
        "owned-open authority {authority:?} does not authorize the observed store state \
         {observed:?}; {RESTART}"
    )]
    AuthorityMismatch {
        observed: Box<StoreReadiness>,
        authority: Box<OwnedOpenAuthority>,
    },
    #[error(
        "migration authorization is stale: authorized {authorized:?}, observed {observed:?}; \
         {advice}",
        advice = Self::stale_plan_advice(.observed.as_ref())
    )]
    StaleMigrationPlan {
        authorized: Box<MigrationPlan>,
        observed: Box<StoreReadiness>,
    },
    #[error("another creator won absent-path initialization; current state is {0:?}; {RESTART}")]
    InitializationConflict(Box<StoreReadiness>),
    #[error("database file identity could not be established: {0}")]
    FileIdentity(std::io::Error),
    #[error("database path no longer names the file classified read-only")]
    PathIdentityChanged,
    #[error("store migration failed before an owned store could be returned: {0}")]
    Migration(#[from] MigrationError),
    #[error("store open failed before an owned store could be returned: {0}")]
    Open(#[from] WriteError),
    /// The hot-journal rollback succeeded but the store could not be
    /// reopened through the normal owned-open path afterwards. Typed
    /// separately (and without `#[from]`, which would duplicate the
    /// `Open` `From<WriteError>`) so a failed recovery is never read as an
    /// ordinary open failure.
    #[error("hot-journal recovery failed before an owned store could be returned: {0}")]
    HotJournalRecovery(WriteError),
    #[error("store preparation completed without a second Ready classification: {0:?}")]
    PostActionNotReady(Box<StoreReadiness>),
}

/// The way out when the store changed between its read-only observation and
/// the open: the next start observes it again and acts on what it finds.
const RESTART: &str = "the store changed while it was being opened; close any other Grapt \
                       process using this profile and start again";

impl OwnedOpenError {
    /// What to do about a stale plan, given the state observed now. An
    /// obstructed store keeps its refusal: no restart would get past it.
    fn stale_plan_advice(observed: &StoreReadiness) -> &'static str {
        match observed {
            StoreReadiness::Unreadable(_) | StoreReadiness::QuarantinedOrCorrupt(_) => {
                "the observed store is obstructed; the refusal stands until the obstruction \
                 is resolved"
            }
            _ => RESTART,
        }
    }
}
