use std::num::NonZeroUsize;
use std::time::Duration;

/// Product-owned, explicit resource policy for provider I/O.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProductionProviderLimits {
    pub connect: Duration,
    pub response_head: Duration,
    pub active_attempts: NonZeroUsize,
    pub child_attempts: NonZeroUsize,
}
