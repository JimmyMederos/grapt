pub use grapt_config::fallback::{FallbackChain, FallbackTarget};

/// Only response-head statuses qualify. A stream failure may follow output
/// and must use the runtime's existing recovery rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackPolicy {
    Outage,
    RateLimitExhausted,
}

impl FallbackPolicy {
    pub fn permits(self, status: u16) -> bool {
        match status {
            429 => self == Self::RateLimitExhausted,
            502 | 503 | 504 | 529 => true,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackTrace {
    pub status: u16,
    pub from: FallbackTarget,
    pub to: FallbackTarget,
}
