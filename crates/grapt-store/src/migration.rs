//! Public migration API surface: contract types, backup-first migration runner,
//! read-only preflight, and bound-database handle.

pub use crate::bound_database::{BoundDatabaseError, BoundDatabaseFile};
pub use crate::migration_contract::{Migration, MigrationError};
pub use crate::migration_engine::{
    apply, apply_with_clock, preflight, BackupReceipt, MigrationOutcome,
};
