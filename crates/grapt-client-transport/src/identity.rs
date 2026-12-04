//! Typed wire identities and the one route from them to text.
//!
//! Every module of this crate names sessions, events, executions, tool calls
//! and permissions by these types, so they sit below all of them: the
//! contract, the transport and the preset state read identities from here, and
//! the `wire` module re-exports them under the paths clients already use.

use grapt_api::u3a::{DtoCodecError, WireId};
use thiserror::Error;

/// The session identity this client uses everywhere.
///
/// This alias is the whole of review blocker 1. It is not a convenience: it is
/// the only spelling of a session identity anywhere in this crate. There is no
/// `String` session id in a struct field, a map key, an `Option`, a function
/// parameter or a projection, so a client CANNOT hold two spellings of one
/// session and render them as two, and cannot admit an identity the domain
/// refuses. `tests/typed_identity.rs` is the structural gate that keeps it that
/// way after this commit, because a type discipline nobody mechanically checks
/// is a type discipline that decays at the next edit.
pub type SessionWireId = WireId<grapt_types::SessionId>;

/// The event identity carried by every frame's `id`.
pub type EventWireId = WireId<grapt_types::EventId>;

/// The execution identity carried by the `session.execution.*` members.
pub type ExecutionWireId = WireId<grapt_types::ExecutionId>;

/// The permission identity carried from list through reply without flattening.
pub type PermissionWireId = WireId<grapt_types::PermissionId>;
/// One tool call's identity, kept TYPED so reconnect deduplication compares
/// identities rather than strings.
pub type ToolCallWireId = WireId<grapt_types::ToolCallId>;
/// A durable message's identity. Kept for user rows: the newest one names the
/// turn a history read ends on, which a count of folded rows cannot once the
/// read covers only a window.
pub type MessageWireId = WireId<grapt_types::MessageId>;

/// The wire spelling of a typed identity, for RENDERING only.
///
/// ## Why this is a trait and not a `Display` impl
///
/// `WireId<T>` is a foreign type, so this crate cannot give it `Display` — but
/// that constraint turns out to be the right answer rather than a workaround.
/// A `Display` impl would make `format!("{id}")` compile everywhere, and
/// "everywhere" includes the places that should be comparing identities rather
/// than printing them. That is exactly how the previous revision flattened:
/// once an identity renders as easily as a string, it starts being carried as
/// one.
///
/// So spelling an identity is a deliberate call with a name that says what it
/// is for. It appears in `view.rs` — which paints characters on a terminal and
/// legitimately needs text — in the double's JSON encoding, and nowhere that
/// makes a decision. `tests/typed_identity.rs` gates that.
pub trait Spelled {
    /// The identity's exact wire spelling.
    fn spelled(&self) -> &str;
}

/// The typed identity behind a wire value, for the seams that HAND IT ON
/// rather than render it.
///
/// `Spelled` is the route to text and is confined to the modules that paint or
/// encode. A seam that speaks the domain's own type — a subscription naming its
/// Session — needs the identity, not its spelling, so it uses this instead of
/// reaching through `as_inner` and building a `String` nobody asked for. Like
/// `Spelled`, it lives here because this module owns the seam; unlike it, the
/// result is still typed, so nothing downstream can flatten it by accident.
pub trait Typed {
    /// The domain identity this wire value carries.
    type Id: Clone;

    /// The identity itself, not a spelling of it.
    fn typed(&self) -> Self::Id;
}

impl Typed for SessionWireId {
    type Id = grapt_types::SessionId;

    fn typed(&self) -> Self::Id {
        self.as_inner().clone()
    }
}

impl Spelled for SessionWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

impl Spelled for EventWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

impl Spelled for ExecutionWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

impl Spelled for ToolCallWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

impl Spelled for PermissionWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

impl Spelled for MessageWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

impl Spelled for WireId<grapt_types::OperationId> {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

/// Why a wire value could not be produced or read.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum WireError {
    #[error("codec refused the payload: {reason}")]
    Codec { reason: String },
    #[error("value `{value}` is not a valid {what}")]
    Invalid { what: &'static str, value: String },
}

impl From<DtoCodecError> for WireError {
    fn from(error: DtoCodecError) -> Self {
        WireError::Codec {
            reason: format!("{error:?}"),
        }
    }
}

/// Parse a session id at the wire edge, once.
///
/// `WireId::parse` delegates to `grapt_types::SessionId`'s own `FromStr`, so
/// the law applied here is the RATIFIED domain identity — `ses_` followed by a
/// non-empty `[A-Za-z0-9_]` suffix — and not a prefix test written out again in
/// this crate.
///
/// ## Why the authoritative newtype outranks the frozen pattern
///
/// The frozen compatibility record spells the session id pattern `^ses`: three
/// characters, no underscore. The previous revision honoured exactly that with
/// `starts_with("ses")` and even carried a positive test asserting that `sesABC`
/// is accepted. That was the defect review named, and it is worth being precise
/// about WHY, because the two authorities really do disagree and the disagreement
/// is not symmetric.
///
/// `^ses` is the WEAKER of the two. Every id the domain can represent matches
/// it, but it also matches ids the domain cannot represent at all — `sesABC` is
/// one, and `grapt_types::SessionId` refuses it. So honouring the looser
/// pattern does not buy compatibility; it buys a client that accepts an
/// identity it can never key, compare or hand back, and that fails later and
/// somewhere else. Parsing through the newtype refuses it at the edge instead,
/// which is the only place the refusal is cheap and legible.
pub fn session_id(value: &str) -> Result<SessionWireId, WireError> {
    WireId::parse(value.to_owned()).ok_or_else(|| WireError::Invalid {
        what: "session id",
        value: value.to_owned(),
    })
}

/// Parse one tool call identity at the edge, like every other identity here.
pub fn tool_call_id(value: &str) -> Result<ToolCallWireId, WireError> {
    WireId::parse(value.to_owned()).ok_or_else(|| WireError::Invalid {
        what: "tool call id",
        value: value.to_owned(),
    })
}

pub fn permission_id(value: &str) -> Result<PermissionWireId, WireError> {
    WireId::parse(value.to_owned()).ok_or_else(|| WireError::Invalid {
        what: "permission id",
        value: value.to_owned(),
    })
}

/// Parse a durable message id at the wire edge, once.
pub fn message_id(value: &str) -> Result<MessageWireId, WireError> {
    WireId::parse(value.to_owned()).ok_or_else(|| WireError::Invalid {
        what: "message id",
        value: value.to_owned(),
    })
}

/// Parse an event id at the wire edge, once, through `grapt_types::EventId`.
pub fn event_id(value: &str) -> Result<EventWireId, WireError> {
    WireId::parse(value.to_owned()).ok_or_else(|| WireError::Invalid {
        what: "event id",
        value: value.to_owned(),
    })
}

/// Parse an execution id at the wire edge, once.
///
/// `ExecutionId` is an OPAQUE identity — the domain gives it no prefix law,
/// only non-emptiness — so this parse is genuinely weaker than the session one.
/// It is still a parse rather than a `String`, because the point of the newtype
/// is that an execution id cannot be passed where a session id is expected; the
/// compiler enforces that even where the value law is thin.
pub fn execution_id(value: &str) -> Result<ExecutionWireId, WireError> {
    WireId::parse(value.to_owned()).ok_or_else(|| WireError::Invalid {
        what: "execution id",
        value: value.to_owned(),
    })
}
