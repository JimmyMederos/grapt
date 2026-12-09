//! OS console events are distinct from raw keyboard events.
//!
//! Windows reports console control events; Unix reports termination signals.
//! Both are turned into the same two intents, because the behaviour is one
//! rule: an interrupt asks the turn to stop, and an unavoidable exit closes the
//! window deliberately.
//!
//! These two things must not be reachable from the rest of the program: the
//! console's own events, and the rule that once a close begins nothing may
//! write to the terminal again. This module owns neither product behaviour nor
//! the terminal interface: it reports an [`event::Event`] with an [`Intent`], and it
//! carries the [`Access`] flag that keeps cleanup and diagnostics off a
//! terminal that is going away.
//!
//! The variants are platform-split rather than shared with `cfg` on each arm.
//! A variant only one platform can construct is dead code on the other, and a
//! lint that says so is right: an `Event::Close` on Unix would be a claim this
//! platform never makes.
mod access;
mod event;
mod listener;

#[cfg(unix)]
pub use access::release;
pub use access::{enter, Access, Restore};
pub use event::Intent;
pub use listener::{Listener, ListenerError};
