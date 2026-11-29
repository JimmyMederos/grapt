//! Location-owned bind intent and listener acquisition.
//!
//! This module owns one boundary: the step between a validated,
//! bounded statement of *where to listen* and an acquired operating-system
//! listener held by exactly one owner.
//!
//! # What it owns
//!
//! * [`BindHost`], [`BindPort`] and [`ListenerBindPlan`] — a closed bind intent
//!   in which "no port", "port zero" and "search from a base port" cannot
//!   collapse into one nullable integer.
//! * [`BindLimits`] — positive, `Default`-free bounds on resolution and on
//!   bind attempts.
//! * [`NameResolver`] — injected, bounded name resolution, with the
//!   literal-address-only production adapter [`LiteralAddressResolver`] and the
//!   [`DeterministicNameResolver`] fake.
//! * [`ListenerBinder`], [`BoundListener`], [`BindReceipt`] and
//!   [`ClosedListener`] — acquisition, single non-clone ownership, a truthful
//!   requested-versus-observed receipt, and an explicit close distinct from the
//!   `Drop` backstop.
//! * [`BindError`] and [`ResolveError`] — failures classified from
//!   [`std::io::ErrorKind`], never from operating-system error text.
//!
//! The bind plan and resolver determine how to acquire the socket. The HTTP
//! host takes ownership of the resulting listener to serve requests. Binding
//! alone does not establish server readiness.

mod config;
mod listener;

pub use config::{
    AdapterUnavailableReason, BindHost, BindHostName, BindLimits, BindPort, BoxFuture,
    DeterministicNameResolver, HostNameError, LimitError, LimitField, ListenerBindPlan,
    LiteralAddressResolver, MaxBindAttempts, MaxResolvedAddresses, NameResolver, ResolveError,
    ResolvedAddresses, MAX_HOST_NAME_BYTES,
};
pub use listener::{
    AcceptError, AcceptedConnection, BindError, BindReceipt, BoundListener, ClosedListener,
    ListenerBinder,
};
