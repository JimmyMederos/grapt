//! The clock a test injects when it needs one reading and no other.

use grapt_types::{ClockAuthority, Timestamp};

/// Always reads the given millisecond.
#[derive(Debug)]
pub struct FixedClock(pub i64);

impl ClockAuthority for FixedClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.0)
    }
}
