//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../live_host.rs"]
mod live_host;
#[path = "../loopback.rs"]
mod loopback;
#[path = "../windows.rs"]
mod windows;
