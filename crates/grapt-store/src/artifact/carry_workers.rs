//! A service-wide bound on the threads that read-depth carry checks fan out to.
//!
//! The structural check of a carried artifact is a few small file operations,
//! so on a cold page cache it is bound by I/O latency, not CPU. One Session can
//! carry thousands of artifacts; checking them one at a time leaves the device
//! idle between operations. Helpers overlap that latency. They come from ONE
//! budget per service, so concurrent cold reads share the bound instead of
//! multiplying threads: a read that finds no idle helper checks on its own
//! thread, exactly as before.

use std::sync::Mutex;

/// The helper threads a service lends to structural carry checks.
#[derive(Debug)]
pub struct CarryWorkers {
    idle: Mutex<usize>,
}

impl CarryWorkers {
    /// Helpers per service: cold timing on a 4,879-reference carry flattened
    /// at about this depth.
    pub const DEFAULT_HELPERS: usize = 16;

    pub fn new(helpers: usize) -> Self {
        Self {
            idle: Mutex::new(helpers),
        }
    }

    /// Up to `wanted` helpers, released when the lease drops. A poisoned
    /// budget lends none, so the caller still checks everything itself.
    pub(in crate::artifact) fn lease(&self, wanted: usize) -> Lease<'_> {
        let count = match self.idle.lock() {
            Ok(mut idle) => {
                let count = (*idle).min(wanted);
                *idle -= count;
                count
            }
            Err(_) => 0,
        };
        Lease {
            workers: self,
            count,
        }
    }
}

impl Default for CarryWorkers {
    fn default() -> Self {
        Self::new(Self::DEFAULT_HELPERS)
    }
}

pub(in crate::artifact) struct Lease<'a> {
    workers: &'a CarryWorkers,
    count: usize,
}

impl Lease<'_> {
    pub(in crate::artifact) fn count(&self) -> usize {
        self.count
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Ok(mut idle) = self.workers.idle.lock() {
            *idle += self.count;
        }
    }
}
