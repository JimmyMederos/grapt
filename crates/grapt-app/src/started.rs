//! The embedded hosts started for commands, held until the command line
//! returns and then stopped off its runtime.
use std::sync::Mutex;
use std::time::Duration;

use grapt_product::embed::{self, EmbeddedHost};

/// How long a host may take to drain and release its profile.
pub(crate) const STOP_ALLOWANCE: Duration = embed::DROP_STOP_ALLOWANCE;

/// Hosts started for commands, stopped once the command line returns.
#[derive(Debug, Default)]
pub(crate) struct Started(Mutex<Vec<EmbeddedHost>>);

impl Started {
    /// Hold `host` until the command line returns. Its caller may be a
    /// runtime worker, so should a panic have poisoned the list, `host` stops
    /// on a thread of its own instead, as it is dropped there.
    pub(crate) fn keep(&self, host: EmbeddedHost) {
        match self.0.lock() {
            Ok(mut hosts) => hosts.push(host),
            Err(_) => {
                // A thread that cannot start drops `host` here: the stop then
                // blocks this caller, but still happens.
                let _stopping = std::thread::Builder::new()
                    .name("embedded host stop".to_owned())
                    .spawn(move || drop(host));
            }
        }
    }

    pub(crate) fn stop_all(&self) -> Result<(), String> {
        let hosts = self.0.lock().map(|mut hosts| std::mem::take(&mut *hosts)).map_err(|_| {
            "a panic left the embedded hosts unstoppable; each releases its profile when this process exits, so check its server log before restarting".to_owned()
        })?;
        let failures: Vec<String> = hosts
            .into_iter()
            .filter_map(|host| host.shutdown(STOP_ALLOWANCE).err())
            .map(|error| error.to_string())
            .collect();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }
}
