//! Typed hook registration without exposing mutable connection authority.
use super::EventStore;
use crate::session_list::{install_vm_budget, SqliteVmBudget, VmBudgetGuard};
use rusqlite::hooks::Action;

impl EventStore {
    /// Bound synchronous reads while retaining the governed-write authorizer.
    pub fn read_budget(&mut self, budget: SqliteVmBudget) -> rusqlite::Result<VmBudgetGuard<'_>> {
        install_vm_budget(&mut self.conn, budget)
    }

    /// Observe or veto commits without replacing the governed-write authorizer.
    pub fn commit_hook<F>(&mut self, hook: Option<F>) -> rusqlite::Result<()>
    where
        F: FnMut() -> bool + Send + 'static,
    {
        self.conn.commit_hook(hook)
    }

    /// Observe row changes without replacing the governed-write authorizer.
    pub fn update_hook<F>(&mut self, hook: Option<F>) -> rusqlite::Result<()>
    where
        F: FnMut(Action, &str, &str, i64) + Send + 'static,
    {
        self.conn.update_hook(hook)
    }

    /// Observe rollback without replacing the governed-write authorizer.
    pub fn rollback_hook<F>(&mut self, hook: Option<F>) -> rusqlite::Result<()>
    where
        F: FnMut() + Send + 'static,
    {
        self.conn.rollback_hook(hook)
    }

    /// Register a query-progress observer under exclusive store ownership.
    pub fn progress_handler<F>(&mut self, num_ops: i32, handler: Option<F>) -> rusqlite::Result<()>
    where
        F: FnMut() -> bool + Send + 'static,
    {
        self.conn.progress_handler(num_ops, handler)
    }
}

#[cfg(test)]
mod tests {
    use super::EventStore;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn dropping_store_with_rollback_hook_and_open_transaction_does_not_crash(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut store = EventStore::open_in_memory()?;
        let rollbacks = Arc::new(AtomicUsize::new(0));
        let hook_counter = Arc::clone(&rollbacks);
        store.rollback_hook(Some(move || {
            hook_counter.fetch_add(1, Ordering::SeqCst);
        }))?;
        store.connection().execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TEMP TABLE rollback_drop_probe(id INTEGER);
             INSERT INTO rollback_drop_probe VALUES (1);",
        )?;
        drop(store);
        assert_eq!(rollbacks.load(Ordering::SeqCst), 0);
        Ok(())
    }
}
