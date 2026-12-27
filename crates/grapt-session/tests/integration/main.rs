//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../../../../test-support/fixtures.rs"]
mod fixtures;

#[path = "../../../../test-support/test_authorities.rs"]
mod test_authorities;

#[path = "../../../../test-support/tmp_guard.rs"]
mod tmp_guard;

#[path = "../cross_family_identity.rs"]
mod cross_family_identity;
#[path = "../execution_failure_classes.rs"]
mod execution_failure_classes;
#[path = "../execution_observations.rs"]
mod execution_observations;
#[path = "../fork_visibility.rs"]
mod fork_visibility;
#[path = "../future_failure_vocabulary.rs"]
mod future_failure_vocabulary;
#[path = "../history_call_batches.rs"]
mod history_call_batches;
#[path = "../inbox/main.rs"]
mod inbox;
#[path = "../instruction/main.rs"]
mod instruction;
#[path = "../launch_fact_rollback.rs"]
mod launch_fact_rollback;
#[path = "../lifecycle_hook_notices.rs"]
mod lifecycle_hook_notices;
#[path = "../notices.rs"]
mod notices;
#[path = "../recovery_pages.rs"]
mod recovery_pages;
#[path = "../session_erasure.rs"]
mod session_erasure;
#[path = "../session_list_acceptance_corpus.rs"]
mod session_list_acceptance_corpus;
#[path = "../session_list_degraded.rs"]
mod session_list_degraded;
#[path = "../session_list_keyset.rs"]
mod session_list_keyset;
#[path = "../session_list_projection.rs"]
mod session_list_projection;
#[path = "../session_list_support/mod.rs"]
mod session_list_support;
#[path = "../session_title.rs"]
mod session_title;
#[path = "../step_failure_notice.rs"]
mod step_failure_notice;
#[path = "../subagent_model_selection.rs"]
mod subagent_model_selection;
#[path = "../token_calibration_notice.rs"]
mod token_calibration_notice;
#[path = "../tool_exclusion_changes.rs"]
mod tool_exclusion_changes;
