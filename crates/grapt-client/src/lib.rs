//! Shared typed client, projection and presentation helpers for terminal consumers.
//!
//! ## The one architectural claim
//!
//! This crate observes and drives the product ONLY through the versioned wire
//! DTO/protocol surface. That is ratified law, not a preference:
//!
//! > TUI and desktop consume the same DTO/protocol surface even when embedded;
//! > in-process transport may optimize delivery but not bypass the boundary.
//!
//! and the supersession matrix retires the older reading by name — "Embedded
//! TUI may call Core/runtime directly for speed" is superseded by
//! "Desktop/TUI/CLI use generated versioned DTOs in embedded, daemon and
//! remote transports."
//!
//! So the dependency list is the architecture. There is no `grapt-runtime`,
//! `grapt-store` or `grapt-session` dependency and there
//! must never be one. A client that could reach the engine through a Rust call
//! would render truth the wire cannot carry, and every reconnect and restart
//! law below would be certifying a path the real remote transport never takes.
//! `tests/dependency_direction.rs` is the structural gate;
//! `tests/compile_fail.rs` is the compile-time witness that the bypass has no
//! public route at all.
//!
//! ## Layering
//!
//! - [`contract`] — the frozen wire vocabulary, read from the compatibility
//!   record, including the durable/live asymmetry that makes reconciliation
//!   provable rather than merely asserted.
//!
//! Each layer below is a pure function of the layer above wherever it can be.
//! The reason is not elegance: a projection that is a pure fold over decoded
//! frames can be witnessed against a synthetic transcript carrying the exact
//! defect it exists to catch, including transcripts no server could be made to
//! produce on purpose — a duplicated terminal, a sequence that goes backwards,
//! a gap that heals into a duplicate.
//!
//! ## What this crate deliberately does not port
//!
//! The frozen oracle TUI is a UX oracle, not a blueprint. The god-file map
//! names `tui/src/routes/session/index.tsx` (3,480 LOC) as DO-NOT-PORT and
//! `tui/src/mini/stream-v2.transport.ts` (1,786 LOC) as delete-its-race-and-
//! timer-mechanics. Neither shape appears here: the transcript is a typed
//! projection plus a reducer, the transport is cursor-aware with durable
//! reconciliation, and there is no timer/idle race because idleness is a
//! contract member rather than an inferred timeout.

mod allowance;
#[cfg(feature = "async-http")]
pub mod api;
pub mod bounds;
pub mod cache;
pub mod cells;
pub mod client;
pub mod composer_commands {
    //! Shared command tokens and guidance for native composer surfaces.
    //! Copyright 2025 OpenAI, Apache-2.0 (licenses/openai-codex/). Modified by Grapt:
    //! share native
    //! token boundaries and the existing init task without owning client effects.

    /// Match a whole command token, accepting whitespace before its argument.
    pub fn argument<'a>(text: &'a str, command: &str) -> Option<&'a str> {
        let rest = text.trim().strip_prefix(command)?;
        (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
    }

    /// The ordinary agent task used by `/init`; existing guidance must be preserved.
    pub const INIT_PROMPT: &str = include_str!("../assets/prompt_for_init_command.md");

    /// Guidance after `/compact` schedules compaction for the next message.
    pub const COMPACT_NOTICE: &str = "Compaction will run before your next message.";
}
pub mod composer_history;
pub mod connection;
pub mod contract;
pub mod cursor;
/// A scripted contract double, for tests only: never in a product build.
#[cfg(any(test, feature = "test-double"))]
pub mod double;
pub mod file_finder;
pub mod format {
    //! Numeric labels shared by TUI status, accounting and transcript presenters.
    /// Shared TUI counter spelling: one decimal for thousands and millions.
    pub fn count(value: u64) -> String {
        if value >= 1_000_000 {
            format!("{:.1}M", value as f64 / 1_000_000.0)
        } else if value >= 1_000 {
            format!("{:.1}k", value as f64 / 1_000.0)
        } else {
            value.to_string()
        }
    }
}
pub mod http;
mod identity;
pub mod input_ids;
pub mod keymap {
    //! Backend-independent key vocabulary shared by terminal input parsers.

    /// One key press, in this crate's own vocabulary.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum Key {
        Char(char),
        Enter,
        Escape,
        Backspace,
        Tab,
        Up,
        Down,
        Left,
        Right,
        Home,
        End,
        Delete,
        CtrlLeft,
        CtrlRight,
        Alt(char),
        AltBackspace,
        PageUp,
        PageDown,
        /// A character pressed with the control modifier.
        Ctrl(char),
    }
}
pub mod local;
mod outgoing;
mod percent {
    //! Percent-encoding of what a request carries as text: query values, and the
    //! names a route places in one path segment.

    /// Escape everything outside the unreserved set of RFC 3986.
    ///
    /// That is wider than strictly necessary, and deliberately so: a cursor is an
    /// opaque server token, a location is a Windows path with backslashes, colons
    /// and spaces in it, and a server name may hold a `/`. Encoding only what
    /// "looks dangerous" is how a `&` in a directory name becomes a second query
    /// parameter, or a `/` in a name a second path segment.
    pub(crate) fn encode(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        for byte in value.as_bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    out.push(char::from(*byte))
                }
                other => out.push_str(&format!("%{other:02X}")),
            }
        }
        out
    }

    /// Escape a single path segment without letting lone `.` or `..` become
    /// relative dot-segments in HTTP or in-process routing.
    pub(crate) fn segment(value: &str) -> String {
        match value {
            "." => "%2E".to_owned(),
            ".." => "%2E%2E".to_owned(),
            other => encode(other),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::segment;

        #[test]
        fn lone_dot_segments_are_percent_encoded() {
            assert_eq!(segment("."), "%2E");
            assert_eq!(segment(".."), "%2E%2E");
            assert_eq!(segment("a.b"), "a.b");
        }
    }
}
pub mod permission_input {
    //! Shared post-display input window for permission decisions in both frontends.
    use std::time::Duration;

    const ARM_WINDOW: Duration = Duration::from_millis(400);

    /// A request starts unarmed; presentation and input use the same monotonic clock.
    #[derive(Debug, Default)]
    pub struct PermissionInput {
        visible_since: Option<Duration>,
    }

    impl PermissionInput {
        /// Record the first successful flush, not every subsequent repaint.
        pub fn presented(&mut self, now: Duration) {
            self.visible_since.get_or_insert(now);
        }

        /// Only input after the full visible window may answer this request.
        pub fn ready(&self, now: Duration) -> bool {
            self.visible_since
                .is_some_and(|since| now.saturating_sub(since) >= ARM_WINDOW)
        }
    }
}
pub mod preset;
mod product;
pub mod projection;
pub mod style;
mod subscription;
pub mod supervise;
pub mod transport;
pub mod view;
pub mod vt;
mod watched;
pub mod wire;

pub use bounds::{Bounds, BoundsError};
pub use client::{
    Accepted, CatalogReach, Client, ClientError, Connection, Diagnostics, Done, FormAt, FormCall,
    PeriodicRead, PermissionAsk, PreparedCall, PreparedPreview, PreparedRead, SelectionStamp,
    SessionSearch, SessionSummary,
};
// `EVENT_ID_PREFIX` and `SESSION_ID_PREFIX` are DELETED rather than deprecated.
//
// They were the carriers of review blocker 1: two public string constants whose
// only use was `starts_with`. Leaving them exported would leave the flattened
// acceptance one call away and reachable from outside the crate, which is
// exactly the shape a future author restores by accident. Identity law now has
// one carrier — `grapt_types` — reached through `crate::wire`.
pub use contract::{
    CatalogOperation, ContractError, DurableRef, EventEnvelope, EventMember, FormOperation,
    IntegrationOperation, McpOperation, Method, Operation, PermissionOperation, SessionOperation,
    DURABLE_VERSION,
};
pub use cursor::{Admission, DurableCursor, GapReason, StreamState};
#[cfg(any(test, feature = "test-double"))]
pub use double::{ContractDouble, Fault, PendingPermission};
pub use http::{BasicCredential, HttpConnection, HttpError, StreamCancellation, WatchedSessions};
pub use keymap::Key;
pub use local::LocalConnection;
pub use projection::{
    Applied, ExecutionState, Outcome, ProjectionError, SessionView, SharedSlice, Slice, SliceKind,
    Usage,
};
pub use style::{Emphasis, Paint, Style, Token};
pub use transport::{FramePoll, SseReader, Transport, TransportError, WireRequest, WireResponse};

#[cfg(test)]
mod transport_layer_tests;
