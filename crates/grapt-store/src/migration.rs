//! Public migration API surface: contract types, backup-first migration runner,
//! read-only preflight, and bound-database handle.

pub use crate::persistence::bound_database::{BoundDatabaseError, BoundDatabaseFile};
pub use crate::persistence::migration_contract::{Migration, MigrationError, MigrationStepError};
pub use crate::persistence::migration_engine::{
    apply, apply_with_clock, preflight, BackupReceipt, MigrationOutcome,
};
