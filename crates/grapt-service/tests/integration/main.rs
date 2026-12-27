//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../../../../test-support/test_clock.rs"]
mod test_clock;

#[path = "../authenticated_health_probe.rs"]
mod authenticated_health_probe;
#[path = "../controller_contract.rs"]
mod controller_contract;
#[path = "../controller_corpus.rs"]
mod controller_corpus;
#[path = "../database_transition.rs"]
mod database_transition;
#[path = "../registration_durability.rs"]
mod registration_durability;
#[path = "../schema_conformance.rs"]
mod schema_conformance;
