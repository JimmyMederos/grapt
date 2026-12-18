//! Process-owned resource reuse; permission decisions never survive a request.
use super::worker::Worker;
use crate::profile_security::request_budget::RequestBudget;
use std::{
    io,
    sync::{
        atomic::{AtomicU32, Ordering},
        Mutex, TryLockError,
    },
};

struct State {
    worker: Option<Worker>,
}

static POOL: Pool = Pool::new();

fn access<T>(
    pool: &Pool,
    operation: impl FnOnce(&mut State, &mut RequestBudget) -> io::Result<T>,
) -> io::Result<T> {
    let state = &pool.state;
    let mut budget = RequestBudget::new();
    let mut state = budget.lock(state).map_err(|error| match error {
        TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::TimedOut,
            "profile protection admission timed out",
        ),
        TryLockError::Poisoned(poisoned) => {
            // A failed owner must not leave a usable helper behind.
            poisoned.into_inner().worker.take();
            io::Error::other("profile protection helper owner failed")
        }
    })?;
    let result = operation(&mut state, &mut budget);
    // The last scope can end while this operation owns the helper. Its atomic
    // release prevents a waiter from stranding ownership on admission timeout.
    if pool.owners.load(Ordering::Acquire) == 0 {
        state.worker.take();
    }
    result
}

struct Pool {
    state: Mutex<State>,
    owners: AtomicU32,
}

pub(in crate::profile_security) fn begin_batch() -> io::Result<()> {
    POOL.begin()
}

pub(in crate::profile_security) fn end_batch() -> io::Result<()> {
    POOL.end()
}

pub(super) fn run(operation: &str, bytes: &[u8]) -> io::Result<Vec<u8>> {
    POOL.run(operation, bytes)
}

impl Pool {
    const fn new() -> Self {
        Self {
            state: Mutex::new(State { worker: None }),
            owners: AtomicU32::new(0),
        }
    }

    fn begin(&self) -> io::Result<()> {
        self.owners
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |owners| {
                owners.checked_add(1).filter(|next| *next <= 1024)
            })
            .map_err(|_| io::Error::other("profile protection owner count exceeds its bound"))?;
        Ok(())
    }

    fn end(&self) -> io::Result<()> {
        let previous = self
            .owners
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |owners| {
                owners.checked_sub(1)
            })
            .map_err(|_| io::Error::other("profile protection scope is absent"))?;
        if previous == 1 {
            access(self, |_, _| Ok(()))?;
        }
        Ok(())
    }

    fn run(&self, operation: &str, bytes: &[u8]) -> io::Result<Vec<u8>> {
        access(self, |state, budget| {
            budget.check()?;
            if self.owners.load(Ordering::Acquire) == 0 {
                state.worker.take();
                return Worker::spawn()?.run(operation, bytes, budget);
            }
            state.request(operation, bytes, budget)
        })
    }
}

impl State {
    fn request(
        &mut self,
        operation: &str,
        bytes: &[u8],
        budget: &mut RequestBudget,
    ) -> io::Result<Vec<u8>> {
        // Take custody before probing or writing. Only a complete, correlated
        // response earns reuse. Never replay a potentially mutating operation.
        let mut worker = Worker::acquire(self.worker.take())?;
        let response = worker.run(operation, bytes, budget)?;
        self.worker = Some(worker);
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_final_owner_releases_the_worker() -> io::Result<()> {
        let pool = Pool::new();
        pool.begin()?;
        access(&pool, |state, _| {
            state.worker = Some(Worker::spawn()?);
            Ok(())
        })?;
        pool.begin()?;
        pool.end()?;
        assert!(access(&pool, |state, _| Ok(state.worker.is_some()))?);
        pool.end()?;
        assert!(access(&pool, |state, _| Ok(state.worker.is_none()))?);
        assert!(pool.end().is_err());
        Ok(())
    }

    #[test]
    fn failed_request_discards_worker_and_rechecks_the_next_object() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("grapt-batch-{}", std::process::id()));
        let path = root
            .to_str()
            .ok_or_else(|| io::Error::other("fixture path"))?
            .as_bytes();
        let pool = Pool::new();
        pool.begin()?;
        std::fs::create_dir(&root)?;
        pool.run("directory", path)?;
        pool.run("directory-check", path)?;
        std::fs::remove_dir(&root)?;
        assert!(pool.run("directory-check", path).is_err());
        assert!(access(&pool, |state, _| Ok(state.worker.is_none()))?);
        std::fs::create_dir(&root)?;
        pool.run("directory", path)?;
        pool.end()?;
        std::fs::remove_dir(root)
    }
}
