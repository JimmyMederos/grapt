//! One deterministic source for both injected authorities.

use std::sync::atomic::{AtomicU64, Ordering};

use grapt_types::{ClockAuthority, IdAuthority, IdToken, Timestamp};

/// Always reads the given millisecond, and mints `<prefix><n>` counting up
/// from the given first number.
#[derive(Debug)]
pub struct Authorities {
    millis: i64,
    prefix: &'static str,
    pub next: AtomicU64,
}

impl Authorities {
    pub fn new(millis: i64, prefix: &'static str, first: u64) -> Self {
        Self {
            millis,
            prefix,
            next: AtomicU64::new(first),
        }
    }
}

impl ClockAuthority for Authorities {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.millis)
    }
}

impl IdAuthority for Authorities {
    fn mint(&self) -> IdToken {
        let next = self.next.fetch_add(1, Ordering::SeqCst);
        IdToken::new(format!("{}{next}", self.prefix))
            .unwrap_or_else(|| panic!("a counted fixture identity was refused"))
    }
}
