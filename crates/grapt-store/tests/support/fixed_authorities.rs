//! One reading and one identity, so an open's receipt is reproducible.

use grapt_types::{ClockAuthority, IdAuthority, IdToken, Timestamp};

/// Always reads the same millisecond and always mints the given identity.
#[derive(Debug)]
pub struct FixedAuthorities(pub &'static str);

impl ClockAuthority for FixedAuthorities {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(1_786_060_800_123)
    }
}

impl IdAuthority for FixedAuthorities {
    fn mint(&self) -> IdToken {
        IdToken::new(self.0).unwrap_or_else(|| panic!("the fixed identity must be non-empty"))
    }
}
