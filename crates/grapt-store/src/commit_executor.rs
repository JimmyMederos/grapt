//! Composition selects scheduling; the durable store stays synchronous.
use std::fmt::Debug;

/// Runs the borrowed commit work synchronously, exactly once, before returning.
/// It cannot detach work or substitute a result. Runtime adapters may release
/// their scheduler core while the same thread owns the transaction.
pub trait CommitExecutor: Debug + Send + Sync {
    fn execute(&self, work: &mut dyn FnMut());
}
