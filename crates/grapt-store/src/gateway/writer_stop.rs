use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum TransactionCleanupError {
    #[error("{0}")]
    Rollback(#[from] rusqlite::Error),
    #[cfg(test)]
    #[error("injected rollback failure")]
    InjectedFailure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackContext {
    LeftByWrite,
    PresentAtEntry,
    LeftByExclusiveJob,
    Drain,
}

impl std::fmt::Display for RollbackContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Drain => "",
            Self::LeftByWrite => "the write's transaction could not be rolled back: ",
            Self::PresentAtEntry => {
                "a transaction left open on the store could not be rolled back: "
            }
            Self::LeftByExclusiveJob => {
                "the job left a transaction open that could not be rolled back: "
            }
        })
    }
}

/// A shared cause lets the active job and the draining writer both report a
/// rollback failure without reconstructing the SQLite error.
#[derive(Debug, Clone)]
pub enum WriterStop {
    Cleanup {
        context: RollbackContext,
        error: Arc<TransactionCleanupError>,
    },
    CheckpointLockPoisoned,
    RestoreBusyWait {
        error: Arc<rusqlite::Error>,
    },
}

impl std::fmt::Display for WriterStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cleanup { context, error } => write!(f, "{context}{error}"),
            Self::CheckpointLockPoisoned => {
                f.write_str("a WAL checkpoint panicked under the checkpoint lock")
            }
            Self::RestoreBusyWait { error } => {
                write!(f, "the writer's busy wait could not be restored: {error}")
            }
        }
    }
}

impl std::error::Error for WriterStop {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cleanup { error, .. } => Some(error.as_ref()),
            Self::RestoreBusyWait { error } => Some(error.as_ref()),
            Self::CheckpointLockPoisoned => None,
        }
    }
}

impl PartialEq for WriterStop {
    fn eq(&self, other: &Self) -> bool {
        // GatewayError has historically compared the rendered stop diagnostic.
        self.to_string() == other.to_string()
    }
}

impl Eq for WriterStop {}
