//! Portable terminal output, input normalization, stop control and shim contracts.
//!
//! The application owns process adapters, authorization and durable observations.

use std::time::Duration;

pub mod output;
#[cfg(any(windows, test))]
pub mod shim_protocol;
pub(crate) mod state;
#[cfg(any(windows, test))]
pub mod stop;
#[cfg(any(windows, test))]
pub mod windows_input;

/// How long the supervisor waits to observe a stopped terminal exiting
/// before settling cleanup as unconfirmed. This outlasts the Windows stop
/// chain, including the wait for its final report.
pub const STOP_SETTLE_BOUND: Duration = Duration::from_millis(4000);
