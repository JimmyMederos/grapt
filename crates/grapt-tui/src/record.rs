//! Bounded reads of the small records a profile publishes.
use std::{fs::File, io::Read, path::Path};

/// Why a bounded profile record could not be read.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("profile record exceeds its bound")]
    TooLarge,
}

pub fn read(path: &Path, bound: u64) -> Result<String, RecordError> {
    let mut data = String::new();
    File::open(path)?
        .take(bound + 1)
        .read_to_string(&mut data)?;
    if data.len() as u64 > bound {
        return Err(RecordError::TooLarge);
    }
    Ok(data)
}
