//! Why an election or a fencing check refuses: the writer-row vocabulary
//! every append and election path reports through [`super::WriteError`].

/// Why an election or a fencing check refuses.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ElectionError {
    #[error("sqlite: {0}")]
    Sqlite(String),
    /// SQLite refused the writer row itself (a value of the wrong type, or a
    /// constraint): that row's damage, not a failure of the database holding
    /// it. [`ElectionError::Sqlite`] is only the database's own failure.
    #[error("writer row refused: {0}")]
    RowRefused(String),
    /// No writer has ever been elected for this aggregate. An append carrying
    /// any epoch is refused: an unknown writer is not a stale writer, and
    /// treating it as "epoch 1 by default" would let an unelected process
    /// write the aggregate's first event.
    #[error("no writer is elected for {family}:{aggregate}; refusing to append")]
    UnknownWriter {
        family: &'static str,
        aggregate: String,
    },
    /// The submitted epoch is not the currently elected one. Covers both a
    /// lost owner (submitted < elected) and a fabricated future epoch
    /// (submitted > elected): only the exact elected epoch may write.
    #[error(
        "writer epoch {submitted} is not the elected epoch {elected} for {family}:{aggregate}; refusing to append"
    )]
    StaleWriter {
        family: &'static str,
        aggregate: String,
        submitted: u32,
        elected: u32,
    },
    /// The aggregate's history was erased. It takes no further writer.
    #[error("{family}:{aggregate} was deleted; refusing to elect a writer")]
    Retired {
        family: &'static str,
        aggregate: String,
    },
    /// The stored epoch is not a valid `WriterEpoch` (zero or negative).
    #[error("corrupt elected epoch {value} for {family}:{aggregate}")]
    CorruptEpoch {
        family: &'static str,
        aggregate: String,
        value: i64,
    },
    /// `WriterEpoch::next` hit the ceiling. Checked, never saturating: an epoch
    /// that silently stopped advancing would let a lost owner's writes pass.
    #[error("writer epoch space exhausted for {family}:{aggregate}")]
    EpochExhausted {
        family: &'static str,
        aggregate: String,
    },
}

impl From<rusqlite::Error> for ElectionError {
    fn from(error: rusqlite::Error) -> Self {
        if super::sqlite_storage_failure(&error) {
            ElectionError::Sqlite(error.to_string())
        } else {
            ElectionError::RowRefused(error.to_string())
        }
    }
}
