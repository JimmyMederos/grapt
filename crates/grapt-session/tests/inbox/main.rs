//! Integration witnesses for the session inbox domain.

#[path = "../../../../test-support/tmp_guard.rs"]
mod tmp_guard;

mod admission_coordinates;
mod compaction_admission;
mod compile_fail;
mod fold;
mod image_admission;
mod inbox_gateway;
mod schema_single_commit;
mod seat_mail;
mod startup_origin;
mod step_cap;
mod sustained_history;
mod synthetic_admission;
mod withdrawal;
