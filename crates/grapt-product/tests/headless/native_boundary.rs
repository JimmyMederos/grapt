//! Service process boundaries: an idle main thread parks, and a store from
//! before the mailbox scan indexes gains them after readiness.
use super::*;
#[path = "native_boundary/deferred_indexes.rs"]
mod deferred_indexes;
#[path = "native_boundary/idle_cpu.rs"]
mod idle_cpu;

type TestResult = Result<(), Box<dyn std::error::Error>>;
