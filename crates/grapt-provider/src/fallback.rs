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

impl std::fmt::Display for FallbackTrace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        serde_json::json!({
            "status": self.status,
            "from": { "provider": self.from.provider.as_str(), "model": self.from.model.as_str() },
            "to": { "provider": self.to.provider.as_str(), "model": self.to.model.as_str() },
        })
        .fmt(f)
    }
}
