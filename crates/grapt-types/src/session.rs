//! Session identity. Law: `PRESERVE` — never interchangeable with message,
//! operation, or execution identity (oracle evidence `schema/src/session-id.ts`).

crate::id::prefixed_id! {
    /// Validated `ses_*` stable session identity.
    SessionId, "ses"
}

/// A user-selected restriction on the effects a Session may run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum SessionMode {
    #[default]
    Implement,
    Plan,
}

impl SessionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Implement => "implement",
            Self::Plan => "plan",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "implement" => Some(Self::Implement),
            "plan" => Some(Self::Plan),
            _ => None,
        }
    }
}

/// How a Session was launched: whether it may legitimately run with no window.
///
/// This is a fact about the *launch*, never an inference from who happens to be
/// subscribed. A headless launch is consent to run unwatched, so a window that
/// attaches later and leaves must not stop it. A closed two-valued vocabulary
/// rather than a bare bool or a free string, because it crosses the wire (a
/// launch header) and the durable log (a `session.launched` fact), and the two
/// edges must agree on exactly one spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionLaunch {
    /// Launched with a window (the TUI, or an ordinary client).
    Interactive,
    /// Launched to run with no window at all (the headless CLI).
    Headless,
}

impl SessionLaunch {
    /// The one wire and durable spelling of this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Headless => "headless",
        }
    }

    /// Parse the wire spelling. Case-sensitive and closed: an unrecognized
    /// value is `None`, so a client cannot invent a third mode that half the
    /// readers would then treat as windowed.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "interactive" => Some(Self::Interactive),
            "headless" => Some(Self::Headless),
            _ => None,
        }
    }

    /// Whether this launch may run with no window.
    pub fn is_headless(self) -> bool {
        matches!(self, Self::Headless)
    }
}

/// How long a Session's conversation stays in the provider's prompt cache.
///
/// Fixed at the Session's first turn: moving a conversation from the shorter
/// lifetime to the longer one misses the shorter entry and writes the whole
/// conversation again at the longer lifetime's price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PromptCacheTtl {
    FiveMinutes,
    OneHour,
}

impl PromptCacheTtl {
    /// The one configuration and durable spelling of this lifetime.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FiveMinutes => "5m",
            Self::OneHour => "1h",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "5m" => Some(Self::FiveMinutes),
            "1h" => Some(Self::OneHour),
            _ => None,
        }
    }
}

/// Bounded lifetime for a background shell command (`1s` through `120m`).
///
/// Interactive Sessions keep the 120-minute ceiling; headless `grapt run`
/// defaults to 10 minutes unless the user raises or lowers it within this bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BackgroundTimeout(std::num::NonZeroU64);

impl BackgroundTimeout {
    /// Interactive Sessions' background shell limit (120 minutes).
    pub const INTERACTIVE_MS: u64 = 7_200_000;
    /// Default background shell limit for headless `grapt run` (10 minutes).
    pub const HEADLESS_DEFAULT_MS: u64 = 600_000;
    /// Shortest user-configured background shell limit (1 second).
    pub const MIN_MS: u64 = 1_000;
    /// Longest user-configured background shell limit (120 minutes).
    pub const MAX_MS: u64 = Self::INTERACTIVE_MS;

    pub fn from_ms(ms: u64) -> Option<Self> {
        if !(Self::MIN_MS..=Self::MAX_MS).contains(&ms) {
            return None;
        }
        std::num::NonZeroU64::new(ms).map(Self)
    }

    /// Parse a bounded duration spelling: positive ASCII digits followed by
    /// `s` (seconds), `m` (minutes), or `h` (hours), within `1s..=120m`.
    pub fn parse(raw: &str) -> Option<Self> {
        let (digits, unit) = match raw.as_bytes().last()? {
            b's' => (&raw[..raw.len() - 1], 1_000_u64),
            b'm' => (&raw[..raw.len() - 1], 60_000_u64),
            b'h' => (&raw[..raw.len() - 1], 3_600_000_u64),
            _ => return None,
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let amount: u64 = digits.parse().ok()?;
        let ms = amount.checked_mul(unit)?;
        Self::from_ms(ms)
    }

    pub const fn as_ms(self) -> u64 {
        self.0.get()
    }
}

#[cfg(test)]
mod tests {
    use super::SessionId;

    #[test]
    fn parses_and_round_trips() -> Result<(), Box<dyn std::error::Error>> {
        let id: SessionId = "ses_033601c26ffe".parse()?;
        assert_eq!(id.to_string(), "ses_033601c26ffe");
        assert_eq!(id.as_str(), "ses_033601c26ffe");
        Ok(())
    }

    #[test]
    fn refuses_foreign_prefix() {
        assert!("msg_033601c26ffe".parse::<SessionId>().is_err());
    }

    #[test]
    fn background_timeout_parses_bounded_durations_only() {
        use super::BackgroundTimeout;
        for (raw, ms) in [
            ("1s", 1_000),
            ("90s", 90_000),
            ("10m", 600_000),
            ("30m", 1_800_000),
            ("1h", 3_600_000),
            ("2h", 7_200_000),
            ("120m", 7_200_000),
            ("7200s", 7_200_000),
        ] {
            assert_eq!(
                BackgroundTimeout::parse(raw).map(BackgroundTimeout::as_ms),
                Some(ms),
                "{raw}"
            );
        }
        for bad in [
            "",
            "0s",
            "0m",
            "0h",
            "10",
            "10ms",
            "121m",
            "3h",
            "7201s",
            "-5m",
            "+5m",
            "1.5m",
            " 10m",
            "10m ",
            "999999999999999999999h",
            "auto",
        ] {
            assert_eq!(BackgroundTimeout::parse(bad), None, "{bad}");
        }
        assert!(BackgroundTimeout::from_ms(999).is_none());
        assert!(BackgroundTimeout::from_ms(7_200_001).is_none());
    }
}
