//! Service registration control, installation guards and shared memory storage.
//!
//! # The elected service controller
//!
//! [`ServiceController`] is the single owner of one discovery-registration
//! slot. [`RegistrationRecord`] is its canonical byte contract, and
//! [`FileRegistrationStore`] keeps read/compare/write under one OS file lock.
//! Ensure, stop, replace, rollback, and upgrade have distinct typed results:
//! [`EnsureOutcome`], [`StopOutcome`], [`SwitchReceipt`], [`RollbackReceipt`],
//! and [`UpgradeReceipt`]. A prepared candidate is consumed by commit, so the
//! forbidden rollback-after-commit path does not compile.
//!
//! # Attribution, not liveness
//!
//! Any 2xx proves only that something listened, so liveness and identity are
//! different facts. [`ProbeOutcome`] keeps them apart, and a candidate is
//! admitted from `{ServiceSlotId, ServiceInstanceId, EnvironmentReceipt}`, with
//! PID and endpoint as attributes: a reused PID never inherits ownership, and
//! the same owner keeps its slot across a new PID or ephemeral port.
//! [`AuthenticatedHealthProbe`] is the one bounded outbound probe; attribution
//! still requires exact pid/build/environment/instance agreement.
//!
//! # What this crate deliberately does NOT own
//!
//! It starts no process, owns no listener and serves no request. The controller
//! reads no clock of its own: every registration timestamp arrives through an
//! injected [`grapt_types::authority::ClockAuthority`].
//!
//! The install-prefix adapter owns only a kernel exclusion guard, independent
//! of election; installation manifests, version pointers and history belong
//! to the CLI. The controller's file store proves only canonical registration
//! durability and compare-and-swap ownership, nothing about a live service.

mod authenticated_health_probe;
mod controller;
mod database_transition;
pub mod installation;
pub mod launcher_environment;
pub mod memory;
mod receipt;
mod registration;
mod store;

pub use authenticated_health_probe::{
    AuthenticatedHealthProbe, HealthExpectation, HealthProbeRefusal, HEALTH_PROBE_ALLOWANCE,
};
pub use controller::{
    ControlRefusal, Discovered, EnsureOutcome, Observation, PreparedCandidate, PreparedUpgrade,
    Provenance, ReplacementReason, Retirement, RollbackReceipt, ServiceController, SlotState,
    StopOutcome, SwitchReceipt, UpgradeReceipt, UpgradeTransitionRefusal,
};
pub use database_transition::{
    prepare_database_transition, DatabaseTransitionRefusal, QuiescedSource,
};
pub use receipt::{AttachmentRefusal, ProbeOutcome};
pub use registration::{
    RegistrationBuildError, RegistrationDecodeError, RegistrationRecord, MAX_REGISTRATION_BYTES,
    MAX_REGISTRATION_FIELD_BYTES,
};
pub use store::{
    CasOutcome, ElectedControllerAuthority, FileRegistrationStore, LockAttemptPolicy,
    PostCommitUnlockWarning, RegistrationMutationPermit, RegistrationStore, StoreError,
};
