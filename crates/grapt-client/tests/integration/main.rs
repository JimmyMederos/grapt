//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../after_cut_recovery.rs"]
mod after_cut_recovery;
#[path = "../allowed_external_dependencies.rs"]
mod allowed_external_dependencies;
#[path = "../held_identity_routing.rs"]
mod held_identity_routing;
#[path = "../held_reasoning.rs"]
mod held_reasoning;
#[path = "../local_connection.rs"]
mod local_connection;
#[path = "../positions_negotiation.rs"]
mod positions_negotiation;
#[path = "../positions_snapshot.rs"]
mod positions_snapshot;
#[path = "../resume_equivalence.rs"]
mod resume_equivalence;
#[path = "../resume_header.rs"]
mod resume_header;
#[path = "../single_ingress.rs"]
mod single_ingress;
#[path = "../slice_identity.rs"]
mod slice_identity;
#[path = "../snapshot_join.rs"]
mod snapshot_join;
#[path = "../typed_identity.rs"]
mod typed_identity;
