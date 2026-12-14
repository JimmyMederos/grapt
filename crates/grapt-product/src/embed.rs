//! An in-process host: the composition `grapt-server` serves, owned by a
//! process that shares its terminal with an interface.
//!
//! A profile host still takes the profile's election, binds its loopback
//! listener and publishes its registration, ready receipt and credential, so
//! a second process attaches to it as it would to `grapt-server`. The owner
//! talks to it in-process through [`EmbeddedHost::service`].
//!
//! The host installs no signal handler, reads no stdin, writes nothing to
//! stdout or stderr and never exits the process: its records go to the log
//! file the owner installed, and every failure returns as an [`EmbedError`].
//! It runs on its own thread and multi-thread runtime. The owner still owns
//! process entry: helper dispatch, the installation guard, launcher-environment
//! policy and the log file, with its placement and rotation. Rust's default
//! panic hook writes to stderr, so an owner that draws on the terminal also
//! installs a panic hook that writes to its log before it starts a host.
//!
//! Every request through [`EmbeddedHost::service`] or a clone of it is refused
//! once the host stops: its in-process ingress closes before the profile is
//! released.
use std::path::{Path, PathBuf};
use std::time::Duration;

use grapt_api::AuthenticatedApiService;

use crate::compose::embedded::{Composition, Failure, Owner, Refusal};

/// How long dropping an [`EmbeddedHost`] waits for its orderly stop.
pub const DROP_STOP_ALLOWANCE: Duration = Duration::from_secs(30);

/// What the embedded host serves.
#[derive(Debug, Clone)]
pub enum EmbedMode {
    /// The durable profile at `root`, created when absent.
    Profile { root: PathBuf },
    /// A volatile service over the read-only provider profile at
    /// `provider_profile`, which it never writes.
    Ephemeral { provider_profile: PathBuf },
}

/// Why an embedded host did not start or did not stop cleanly. Each message
/// names its repair.
#[derive(Debug, thiserror::Error)]
pub enum EmbedError {
    /// Another running host owns this profile.
    #[error("{0}")]
    Contended(String),
    /// Startup or shutdown was refused. The typed refusal, when there is
    /// one, stays reachable through [`std::error::Error::source`].
    #[error("{0}")]
    Refused(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The host's records have no file to go to.
    #[error("the embedded host's records need a log file, or they would reach the terminal the interface draws on; install one with grapt_product::install_log_file before anything is logged")]
    Log,
    /// The host thread could not start or ended without its result.
    #[error("{0}")]
    Host(String),
    /// The host was not ready within the allowance. It stops by itself once
    /// its startup finishes.
    #[error("embedded host was not ready within {0:?}; it stops by itself when its startup finishes, so starting it again reports the profile in use until then; see its log")]
    StartTimeout(Duration),
    /// The host was asked to stop and had not finished within the allowance.
    #[error("embedded host did not stop within {0:?}; it still owns the profile, so starting it again reports the profile in use until the host finishes")]
    StopTimeout(Duration),
}

/// The credential a second client presents to the host's listener.
#[derive(Clone)]
pub struct HostCredential {
    username: String,
    secret: String,
}

impl HostCredential {
    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }
}

impl std::fmt::Debug for HostCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostCredential")
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// A ready host. Stop it with [`EmbeddedHost::shutdown`]. Dropping it stops
/// it too and blocks the dropping thread for up to [`DROP_STOP_ALLOWANCE`],
/// so drop it outside any async runtime's worker threads.
pub struct EmbeddedHost {
    service: AuthenticatedApiService,
    credential: HostCredential,
    endpoint: String,
    owner: Option<Owner>,
}

impl std::fmt::Debug for EmbeddedHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EmbeddedHost")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

/// Start a host and wait up to `ready_allowance` until it is ready:
/// registered, published and serving. This blocks, so call it outside any
/// async runtime. The process log must already go to a file.
pub fn start(mode: EmbedMode, ready_allowance: Duration) -> Result<EmbeddedHost, EmbedError> {
    if !grapt_tools::diagnostics::file_installed() {
        return Err(EmbedError::Log);
    }
    let composition = match mode {
        EmbedMode::Profile { root } => Composition::Profile(root),
        EmbedMode::Ephemeral { provider_profile } => Composition::Ephemeral(provider_profile),
    };
    let owner = crate::compose::spawn_embedded(composition).map_err(|error| {
        EmbedError::Host(format!(
            "embedded host thread could not start: {:?}; free system resources and retry",
            error.kind()
        ))
    })?;
    let (ready, owner) = owner
        .wait_ready(ready_allowance)
        .map_err(|error| match error {
            Failure::Timeout => EmbedError::StartTimeout(ready_allowance),
            error => failure(error),
        })?;
    Ok(EmbeddedHost {
        service: ready.service,
        credential: HostCredential {
            username: ready.username,
            secret: ready.secret,
        },
        endpoint: ready.endpoint,
        owner: Some(owner),
    })
}

/// Install the profile trust decision `approval` encodes, which the user
/// just made for the profile at `root`, before a host serves it. Serve the
/// returned root: the canonical one the decision covers.
pub fn approve(root: &Path, approval: &str) -> Result<PathBuf, EmbedError> {
    crate::server::install_approval(root, approval)
        .map_err(|error| EmbedError::Refused(Box::new(error)))
}

impl EmbeddedHost {
    /// The host's authenticated service, for in-process requests. Once the
    /// host stops, it and every clone answer `503 Service Unavailable`, and
    /// their open response bodies end.
    pub fn service(&self) -> &AuthenticatedApiService {
        &self.service
    }

    /// The credential the host's listener and published receipt accept.
    pub fn credential(&self) -> &HostCredential {
        &self.credential
    }

    /// The loopback endpoint other processes attach to, as `http://host:port`.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Set once the host's prompt driver ends without being asked: what to
    /// tell the user. The host keeps the profile until [`Self::shutdown`];
    /// the full reason is in its log.
    pub fn driver_ended(&mut self) -> Option<&str> {
        self.owner.as_mut().and_then(Owner::ended)
    }

    /// Stop the host and wait up to `allowance` for it to finish: the prompt
    /// driver drains, the seat and listener stop, then the registration,
    /// ready receipt and election are released.
    pub fn shutdown(mut self, allowance: Duration) -> Result<(), EmbedError> {
        match self.owner.take() {
            Some(owner) => owner.stop(allowance).map_err(|error| match error {
                Failure::Timeout => EmbedError::StopTimeout(allowance),
                error => failure(error),
            }),
            None => Ok(()),
        }
    }
}

impl Drop for EmbeddedHost {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            if owner.stop(DROP_STOP_ALLOWANCE).is_err() {
                grapt_extensions::server_log::error(
                    "embedded host did not stop cleanly when dropped",
                );
            }
        }
    }
}

fn failure(error: Failure) -> EmbedError {
    match error {
        Failure::Refused(Refusal {
            contended: true,
            reason,
        }) => EmbedError::Contended(reason),
        Failure::Refused(Refusal { reason, .. }) => EmbedError::Refused(reason.into()),
        Failure::Early => EmbedError::Host(
            "embedded host stopped before it was ready; see its log and retry".to_owned(),
        ),
        Failure::Lost(panicked) => EmbedError::Host(format!(
            "embedded host thread {}; see its log, then restart to reconcile the profile",
            if panicked {
                "panicked"
            } else {
                "ended without a result"
            }
        )),
        Failure::Timeout => EmbedError::Host(
            "embedded host did not answer in time; see its log and retry".to_owned(),
        ),
    }
}
