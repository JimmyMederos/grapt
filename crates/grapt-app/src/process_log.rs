//! Where this process's service records go once it hosts a service.
//!
//! The terminal interface draws on the terminal, so a hosted service never
//! writes there: a profile's service writes the profile's `server.log`,
//! opened and rotated as for a product child, and a panic is recorded there
//! too. A volatile run writes no profile file and runs no interface, so its
//! records go to stderr, as its child's did. The destination is chosen once,
//! by the first service this process hosts. A panic also reaches stderr as
//! usual, except while the interface owns the terminal.
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use grapt_cli::{ExitClass, HostFailure};

/// Set while the interface draws on the terminal.
static TERMINAL_OWNED: AtomicBool = AtomicBool::new(false);

/// The interface owns the terminal while this lives: a panic then reaches
/// only the log.
pub(crate) struct TerminalOwned(());

impl TerminalOwned {
    pub(crate) fn claim() -> Self {
        TERMINAL_OWNED.store(true, Ordering::Release);
        Self(())
    }
}

impl Drop for TerminalOwned {
    fn drop(&mut self) {
        TERMINAL_OWNED.store(false, Ordering::Release);
    }
}

/// Where the first hosted service's records go.
pub(crate) enum Destination<'a> {
    Profile(&'a Path),
    Stderr,
}

#[derive(Debug, Default)]
pub(crate) struct ProcessLog {
    installed: Mutex<bool>,
}

impl ProcessLog {
    /// Send this process's records to `destination`, unless an earlier
    /// hosted service chose already, and record every later panic there.
    pub(crate) fn install(&self, destination: Destination<'_>) -> Result<(), HostFailure> {
        let mut installed = self.installed.lock().map_err(|_| {
            refusal("a panic left the server log's setup unfinished; restart and see the profile's server log".to_owned())
        })?;
        if *installed {
            return Ok(());
        }
        let file = match destination {
            Destination::Profile(profile) => grapt_cli::server_log::open(profile)
                .map_err(|error| refusal(format!(
                    "server log cannot be opened: {error}; repair access to the profile's logs directory and retry"
                )))?,
            Destination::Stderr => stderr()?,
        };
        grapt_product::install_log_file(file)
            .map_err(|error| refusal(format!(
                "server log cannot be installed: {error}; report this, since nothing should log before a service starts"
            )))?;
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            grapt_product::log_error(format!("panic: {panic}"));
            if !TERMINAL_OWNED.load(Ordering::Acquire) {
                previous(panic);
            }
        }));
        *installed = true;
        Ok(())
    }
}

#[cfg(unix)]
fn stderr() -> Result<File, HostFailure> {
    use std::os::fd::AsFd;
    std::io::stderr()
        .as_fd()
        .try_clone_to_owned()
        .map(File::from)
        .map_err(stderr_refusal)
}

#[cfg(windows)]
fn stderr() -> Result<File, HostFailure> {
    use std::os::windows::io::AsHandle;
    std::io::stderr()
        .as_handle()
        .try_clone_to_owned()
        .map(File::from)
        .map_err(stderr_refusal)
}

fn stderr_refusal(error: std::io::Error) -> HostFailure {
    refusal(format!(
        "stderr cannot carry the service's records: {:?}; run with a writable stderr",
        error.kind()
    ))
}

fn refusal(message: String) -> HostFailure {
    HostFailure {
        class: ExitClass::Child,
        message,
    }
}
