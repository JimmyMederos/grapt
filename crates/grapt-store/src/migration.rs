//! Public migration API surface: contract types, backup-first migration runner,
//! read-only preflight, and bound-database handle.

pub use crate::persistence::bound_database::{BoundDatabaseError, BoundDatabaseFile};
pub use crate::persistence::migration_contract::{Migration, MigrationError, MigrationStepError};
pub use crate::persistence::migration_engine::{
    apply, apply_with_clock, BackupReceipt, MigrationOutcome,
};

/// The read-only classification of a store before any migration: its
/// vocabulary, and the identity-checked entry points that never retain a
/// handle on the file.
pub mod preflight {
    pub use crate::persistence::migration_engine::authority::{
        preflight_metadata_read_only, preflight_read_only,
    };
    pub use crate::persistence::migration_engine::preflight::*;
}
