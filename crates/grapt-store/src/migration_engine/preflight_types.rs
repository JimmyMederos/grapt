use grapt_types::MigrationId;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPlan {
    pub pending: Vec<MigrationId>,
    pub backup: FutureBackup,
    pub(super) recovery: Option<Box<super::RecoveryEvidence>>,
}

impl MigrationPlan {
    /// A normal migration plan grants no authority to resume a quarantined run.
    pub fn new(pending: Vec<MigrationId>, backup: FutureBackup) -> Self {
        Self {
            pending,
            backup,
            recovery: None,
        }
    }

    /// Whether this authorized plan permits migrating the freshly observed
    /// plan. Bounded launch preflights defer backup hashing until owned-open,
    /// so `None` recovery digest authorizes a matching `Some(_)` observation
    /// without relaxing `PartialEq`.
    pub(crate) fn authorizes(&self, observed: &Self) -> bool {
        self.pending == observed.pending
            && self.backup == observed.backup
            && match (&self.recovery, &observed.recovery) {
                (None, None) => true,
                (Some(auth), Some(obs)) => auth.authorizes(obs),
                _ => false,
            }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FutureBackup {
    pub location: PathBuf,
    pub minimum_free_bytes: u64,
    pub capacity: BackupCapacity,
    pub directory: BackupDirectory,
    pub permissions: BackupPermissions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupCapacity {
    Sufficient,
    Insufficient,
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupDirectory {
    Readable,
    Absent,
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupPermissions {
    pub create_file: CreateBackupFile,
    pub write_file: WriteBackupFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateBackupFile {
    Authorized,
    Refused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteBackupFile {
    Authorized,
    Refused,
}
