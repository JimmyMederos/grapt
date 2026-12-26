//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../../../../test-support/test_clock.rs"]
mod test_clock;

#[path = "../acceptance_corpus.rs"]
mod acceptance_corpus;
#[path = "../allowed_external_dependencies.rs"]
mod allowed_external_dependencies;
#[path = "../basic_ingress.rs"]
mod basic_ingress;
#[path = "../capture_route.rs"]
mod capture_route;
#[path = "../codemode_progress.rs"]
mod codemode_progress;
#[path = "../host_acceptance_corpus.rs"]
mod host_acceptance_corpus;
#[path = "../host_support/mod.rs"]
mod host_support;
#[path = "../http1_hostile.rs"]
mod http1_hostile;
#[path = "../location_acceptance_corpus.rs"]
mod location_acceptance_corpus;
#[path = "../location_config_contract.rs"]
mod location_config_contract;
#[path = "../location_listener_contract.rs"]
mod location_listener_contract;
#[path = "../location_support/mod.rs"]
mod location_support;
#[path = "../loss_window.rs"]
mod loss_window;
#[path = "../model_list_capacity.rs"]
mod model_list_capacity;
#[path = "../observed_usage.rs"]
mod observed_usage;
#[path = "../pending_wire.rs"]
mod pending_wire;
#[path = "../refusal_contract.rs"]
mod refusal_contract;
#[path = "../router_contract.rs"]
mod router_contract;
#[path = "../shutdown_contract.rs"]
mod shutdown_contract;
#[path = "../wire_codec_primitives.rs"]
mod wire_codec_primitives;
#[path = "../wire_presence_ledger.rs"]
mod wire_presence_ledger;
#[path = "../wire_typed_contract.rs"]
mod wire_typed_contract;
