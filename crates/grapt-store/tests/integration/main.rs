//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../support/fixed_authorities.rs"]
mod fixed_authorities;

#[path = "../../../../test-support/test_clock.rs"]
mod test_clock;

#[path = "../../../../test-support/tmp_guard.rs"]
mod tmp_guard;

#[path = "../attempt_receipt_crash_cuts.rs"]
mod attempt_receipt_crash_cuts;
#[path = "../compaction_fact.rs"]
mod compaction_fact;
#[path = "../event_feed.rs"]
mod event_feed;
#[path = "../event_publication.rs"]
mod event_publication;
#[path = "../governed_writes.rs"]
mod governed_writes;
#[path = "../hot_journal_recovery.rs"]
mod hot_journal_recovery;
#[path = "../joined_election.rs"]
mod joined_election;
#[path = "../mailbox.rs"]
mod mailbox;
#[path = "../mailbox_row_progress.rs"]
mod mailbox_row_progress;
#[path = "../mailbox_supersession_history.rs"]
mod mailbox_supersession_history;
#[path = "../mailbox_text_integrity.rs"]
mod mailbox_text_integrity;
#[path = "../owned_open.rs"]
mod owned_open;
#[path = "../posix_lock_retention.rs"]
mod posix_lock_retention;
#[path = "../production_migration.rs"]
mod production_migration;
#[path = "../projection_watermark.rs"]
mod projection_watermark;
#[path = "../read_pool.rs"]
mod read_pool;
#[path = "../read_snapshot.rs"]
mod read_snapshot;
#[path = "../remote_mailbox.rs"]
mod remote_mailbox;
#[path = "../session_list_closure.rs"]
mod session_list_closure;
#[path = "../session_list_migration.rs"]
mod session_list_migration;
#[path = "../session_position_bounds.rs"]
mod session_position_bounds;
#[path = "../shell_schema.rs"]
mod shell_schema;
#[path = "../startup_sync.rs"]
mod startup_sync;
#[path = "../step_ended_fact.rs"]
mod step_ended_fact;
#[path = "../step_failed_fact.rs"]
mod step_failed_fact;
#[path = "../store_gateway.rs"]
mod store_gateway;
#[path = "../store_gateway_wal_cap.rs"]
mod store_gateway_wal_cap;
#[path = "../tool_terminal_fact.rs"]
mod tool_terminal_fact;
#[path = "../update_future_store.rs"]
mod update_future_store;
#[path = "../wal_policy.rs"]
mod wal_policy;

#[path = "../artifact/artifact_store.rs"]
mod artifact_store;
#[path = "../artifact/carry_structural.rs"]
mod carry_structural;
#[path = "../artifact/memory_store.rs"]
mod memory_store;

#[path = "../event/fixture_root.rs"]
mod fixture_root;
#[path = "../event/kind_fixture.rs"]
mod kind_fixture;
#[path = "../event/mail_progress.rs"]
mod mail_progress;
#[path = "../event/summary_restart_adversary.rs"]
mod summary_restart_adversary;

/// The libtest path of test `name` in the module whose `module_path!()` is
/// `module`, for a test that re-runs itself in a child process.
pub(crate) fn exact(module: &str, name: &str) -> String {
    let path = module.split_once("::").map_or(module, |(_, path)| path);
    format!("{path}::{name}")
}
