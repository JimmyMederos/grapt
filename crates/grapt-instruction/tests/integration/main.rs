//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../compaction_version_grid.rs"]
mod compaction_version_grid;
#[path = "../degraded_history.rs"]
mod degraded_history;
#[path = "../f4a_corpus_rows.rs"]
mod f4a_corpus_rows;
#[path = "../fork_sequence_restart.rs"]
mod fork_sequence_restart;
#[path = "../instruction_service.rs"]
mod instruction_service;
