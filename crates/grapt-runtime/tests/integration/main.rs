//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../../../../test-support/test_clock.rs"]
mod test_clock;

#[path = "../coordinator.rs"]
mod coordinator;
#[path = "../d1_recovery_corpus.rs"]
mod d1_recovery_corpus;
#[path = "../durable_vs_live_fixture.rs"]
mod durable_vs_live_fixture;
#[path = "../mail_notification_bounds.rs"]
mod mail_notification_bounds;
#[path = "../mail_supersession.rs"]
mod mail_supersession;
#[path = "../mailbox_advisory.rs"]
mod mailbox_advisory;
#[path = "../mailbox_drain.rs"]
mod mailbox_drain;
#[path = "../mailbox_presentation.rs"]
mod mailbox_presentation;
#[path = "../no_reason_literals.rs"]
mod no_reason_literals;
#[path = "../no_unbounded_channels.rs"]
mod no_unbounded_channels;
#[path = "../session_application.rs"]
mod session_application;
#[path = "../step_policy.rs"]
mod step_policy;
