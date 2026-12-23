//! Witnesses for the MCP transport, registry and publication.
//!
//! Split by concern under the workspace god-file ceiling. They live beside
//! their subject rather than in a `tests/` tree because every one of them
//! drives `pub(super)` surface an integration test could not reach.

mod bounds;
mod child;
pub(super) mod fixtures;
mod liveness;
mod pagination;
mod phases;
mod registry;
mod retirement;
mod session_scope;
mod startup;

mod recovery;

mod rebind;

mod cancellation;

mod producer_version;
mod result_isolation;

mod progress;
