//! Why provider replay is refused, classified before it is rendered.
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayError {
    CompactionOversize(CompactionOversize),
    Invalid(&'static str),
}

/// Which byte bound a provider compaction failed, naming no content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionBound {
    /// One item's whole retained state, fields the replay ignores included.
    State,
    /// One item, reduced to the fields the route takes back.
    Item,
    /// Every item of one compaction together, reduced the same way.
    Total,
    /// The artifact that persists every state as received.
    Envelope,
}

impl CompactionBound {
    pub const fn name(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Item => "item",
            Self::Total => "total",
            Self::Envelope => "envelope",
        }
    }
}

/// A provider compaction refused for its size: the check, what it
/// measured and its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionOversize {
    pub bound: CompactionBound,
    pub bytes: usize,
    pub limit: usize,
}

impl CompactionOversize {
    /// `Ok` when `bytes` is within `limit`.
    pub fn check(bound: CompactionBound, bytes: usize, limit: usize) -> Result<(), Self> {
        if bytes <= limit {
            return Ok(());
        }
        Err(Self {
            bound,
            bytes,
            limit,
        })
    }
}

/// Short enough for the 64-byte fallback reason a descriptor records.
impl fmt::Display for CompactionOversize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bound = self.bound.name();
        write!(f, "oversize {bound}: {} > {} bytes", self.bytes, self.limit)
    }
}

impl std::error::Error for CompactionOversize {}

impl From<CompactionOversize> for ReplayError {
    fn from(oversize: CompactionOversize) -> Self {
        Self::CompactionOversize(oversize)
    }
}

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CompactionOversize(oversize) => oversize.fmt(f),
            Self::Invalid(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for ReplayError {}

impl From<&'static str> for ReplayError {
    fn from(detail: &'static str) -> Self {
        Self::Invalid(detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_oversize_bound_names_its_check_size_and_limit_within_a_reason() {
        use CompactionBound::{Envelope, Item, State, Total};
        for (bound, name) in [
            (State, "state"),
            (Item, "item"),
            (Total, "total"),
            (Envelope, "envelope"),
        ] {
            assert_eq!(CompactionOversize::check(bound, 7, 7), Ok(()));
            let refused = CompactionOversize::check(bound, 8, 7).map_err(ReplayError::from);
            let text = refused.map_err(|error| error.to_string());
            assert_eq!(text, Err(format!("oversize {name}: 8 > 7 bytes")));
            let (bytes, limit) = (usize::MAX / 1000, 1024 * 1024);
            let longest = CompactionOversize {
                bound,
                bytes,
                limit,
            };
            assert!(longest.to_string().len() <= 64, "{longest}");
        }
    }
}
