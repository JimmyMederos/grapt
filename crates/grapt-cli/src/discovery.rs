//! Read-only service discovery with an attributed probe and split-brain check.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use grapt_service::{
    AuthenticatedHealthProbe, FileRegistrationStore, HealthExpectation, LockAttemptPolicy,
    RegistrationRecord, RegistrationStore,
};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize};
use thiserror::Error;

const MAX_CREDENTIAL_BYTES: usize = 512;
const MAX_READY_RECEIPT_BYTES: usize = 8_192;

#[derive(Clone)]
pub struct ClientCredential {
    username: String,
    secret: String,
}

impl fmt::Debug for ClientCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClientCredential")
            .field("username", &"<redacted>")
            .field("secret", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredService {
    registration: RegistrationRecord,
    credential: ClientCredential,
    build: String,
}

impl DiscoveredService {
    #[cfg(feature = "loopback-testkit")]
    pub fn loopback_testkit(registration: RegistrationRecord) -> Self {
        Self {
            registration,
            build: "testkit".into(),
            credential: ClientCredential {
                username: "test".to_owned(),
                secret: "test".to_owned(),
            },
        }
    }

    /// The same versioned health identity authenticated during discovery.
    pub fn product_health(&self) -> Result<grapt_api::ProductHealth, DiscoveryError> {
        let owner = self.registration.owner();
        grapt_api::ProductHealth::new(
            owner.pid().value(),
            &self.build,
            owner.environment().as_str(),
            owner.instance().as_str(),
        )
        .map_err(|_| DiscoveryError::ReadyMismatch)
    }

    pub fn registration(&self) -> &RegistrationRecord {
        &self.registration
    }

    pub fn endpoint(&self) -> &str {
        self.registration.owner().endpoint().as_str()
    }

    pub fn credential(&self) -> &ClientCredential {
        &self.credential
    }

    pub fn status_receipt(&self) -> ServiceStatusReceipt<'_> {
        ServiceStatusReceipt {
            registration: &self.registration,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ServiceStatusReceipt<'a> {
    registration: &'a RegistrationRecord,
}

impl Serialize for ServiceStatusReceipt<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let owner = self.registration.owner();
        let mut state = serializer.serialize_struct("ServiceStatusReceipt", 9)?;
        state.serialize_field("schema", "grapt.cli.service-status.v1")?;
        state.serialize_field("outcome", "ready")?;
        state.serialize_field("serviceSlot", owner.slot().as_str())?;
        state.serialize_field("serviceInstance", owner.instance().as_str())?;
        state.serialize_field("environment", owner.environment().as_str())?;
        state.serialize_field("generation", &owner.generation().value())?;
        state.serialize_field("pid", &owner.pid().value())?;
        state.serialize_field("endpoint", owner.endpoint().as_str())?;
        state.serialize_field("registrationVersion", self.registration.version().as_str())?;
        state.end()
    }
}

#[derive(Debug, Clone)]
pub struct ServiceDiscovery {
    service_root: PathBuf,
    expected_version: String,
}

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error("service registration is absent")]
    Absent,
    #[error("service discovery file {path:?} is unreadable: {kind:?}")]
    Unreadable {
        path: PathBuf,
        kind: std::io::ErrorKind,
    },
    #[error("service discovery file {path:?} is not a regular file")]
    NotRegular { path: PathBuf },
    #[error("service credential is malformed")]
    Credential,
    #[error("service registration is malformed: {0}")]
    Registration(String),
    #[error("service registration protocol is incompatible")]
    IncompatibleProtocol,
    #[error("service health could not be attributed: {0}")]
    Stale(String),
    #[error("service registration changed during attribution")]
    SplitBrain,
    #[error("service ready receipt is absent")]
    ReadyAbsent,
    #[error("service ready receipt is malformed or does not match registration identity")]
    ReadyMismatch,
    #[error("expected registration version is empty or oversized")]
    InvalidVersion,
    #[error("spawned child pid {expected} does not own discovered service pid {found}")]
    ChildOwnerMismatch { expected: u32, found: u32 },
}

/// The launch window: a launched child has this long to publish its own
/// attributed readiness. The deadline bounds the wait's yielding work (pending
/// backoffs and probes); the synchronous segments around each probe (liveness
/// check, byte-bounded registration/receipt/credential reads) run to
/// completion, and the deadline is re-checked after them so overrun is never
/// accepted as readiness. Replaces the former 128-poll count, whose wall time
/// scaled with the same disk latency that delays a legitimate startup.
pub const LAUNCH_WINDOW: Duration = Duration::from_secs(30);
pub const LAUNCH_POLL_INTERVAL: Duration = Duration::from_millis(25);

impl DiscoveryError {
    /// Whether a launch keeps polling: the child has not yet published, or not
    /// yet finished publishing, its own attributed readiness. The product writes
    /// its registration and then its ready receipt, each durably, so a poll
    /// between the two sees `ReadyAbsent`. That is a publication in progress, not
    /// a refusal; on a slow disk the gap is seconds wide.
    pub fn is_launch_pending(&self) -> bool {
        matches!(
            self,
            Self::Absent | Self::Stale(_) | Self::ChildOwnerMismatch { .. } | Self::ReadyAbsent
        )
    }
}

/// What the caller's status read says about a held child between polls.
/// `Exited` means the read returned a status, so the child is already reaped;
/// `StatusFailed` means its state is unknown and the caller must kill and reap
/// it before refusing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildLiveness {
    /// The child still runs.
    Alive,
    /// The status read proved the exit. The message is the caller's.
    Exited(String),
    /// The status read failed. The message is the caller's.
    StatusFailed(String),
}

/// Why a launched child's attributed readiness was not established.
#[derive(Debug, thiserror::Error)]
pub enum ReadinessWait {
    /// The child's status check proved its exit; nothing is left to clean.
    /// The message is the caller's.
    #[error("{0}")]
    Child(String),
    /// The child's status check failed; the caller must kill and reap the
    /// child before refusing. The message is the caller's.
    #[error("{0}")]
    StatusFailed(String),
    /// Discovery refused with an error that further polling cannot change.
    #[error("{0}")]
    Discovery(#[source] DiscoveryError),
    /// The finite launch window ended without the child's readiness, and the
    /// deadline's final liveness check found the child alive; the caller
    /// kills and reaps it.
    #[error("readiness window expired")]
    Window(LaunchWindowObservation),
}

/// What the launch window saw as it ended, so the refusal names its evidence
/// instead of a bare bound.
#[derive(Debug)]
pub struct LaunchWindowObservation {
    waited: Duration,
    /// Probes that completed before the deadline; a probe the deadline cut
    /// off in flight is not counted.
    polls: u16,
    /// The refusal the last completed pending probe saw, if any probe
    /// completed pending.
    last_pending: Option<DiscoveryError>,
}

impl LaunchWindowObservation {
    pub fn polls(&self) -> u16 {
        self.polls
    }

    pub fn last_pending(&self) -> Option<&DiscoveryError> {
        self.last_pending.as_ref()
    }

    /// Test-visible construction; the production path is the launch
    /// window's own end-of-wait report.
    #[cfg(test)]
    pub(crate) fn for_test(polls: u16, last_pending: Option<DiscoveryError>) -> Self {
        Self {
            waited: LAUNCH_WINDOW,
            polls,
            last_pending,
        }
    }
}

/// The window's report, decided by one final liveness sample: the refusal
/// names the child's state at the moment of refusal, not up to a probe
/// allowance earlier, and a child that died in the last allowance is
/// reported as its exit, not as the window.
fn windowed<F>(mut child_alive: F, observation: LaunchWindowObservation) -> ReadinessWait
where
    F: FnMut() -> ChildLiveness,
{
    match child_alive() {
        ChildLiveness::Alive => ReadinessWait::Window(observation),
        ChildLiveness::Exited(message) => ReadinessWait::Child(message),
        ChildLiveness::StatusFailed(message) => ReadinessWait::StatusFailed(message),
    }
}

/// A fresh ID for one product launch. The product records migration progress
/// only under this ID and its own PID, so a previous process that reused the
/// PID cannot extend this launch.
#[derive(Debug)]
pub struct MigrationLaunch(String);

impl MigrationLaunch {
    pub(crate) fn mint() -> std::io::Result<Self> {
        use grapt_types::IdAuthority;
        let ids = grapt_client::input_ids::ClientInputIds::seed()
            .ok_or_else(|| std::io::Error::other("cannot identify product launch"))?;
        Ok(Self(ids.mint().as_str().to_owned()))
    }

    /// The handoff variable the elected product reads. Launchers scrub it from
    /// every other child.
    pub(crate) fn name(&self) -> &'static str {
        grapt_service::launcher_environment::MIGRATION_LAUNCH
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

// The launch ID and child PID select one elected store open. Progress
// only renews the wait. Registration, ownership and health still decide readiness.
struct MigrationWatch {
    path: PathBuf,
    high_water: u64,
    next: tokio::time::Instant,
    // At most one sample is ever outstanding. A sample stuck in the kernel
    // is awaited again instead of leaving another blocked thread behind.
    in_flight: Option<tokio::task::JoinHandle<Option<u64>>>,
}

const MAX_MIGRATION_SECONDS: u64 = 3600;

impl MigrationWatch {
    // A leftover record, including one left by a killed owner, is inert.
    fn sample(path: &Path) -> Option<u64> {
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut options,
            libc::O_NONBLOCK | libc::O_NOFOLLOW,
        );
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0020_0000);
        let file = options.open(path).ok()?;
        let meta = file.metadata().ok()?;
        if meta.is_file()
            && matches!(
                file.try_lock_shared(),
                Err(std::fs::TryLockError::WouldBlock)
            )
        {
            return Some(meta.len());
        }
        None
    }

    async fn refresh(
        &mut self,
        start: tokio::time::Instant,
        deadline: tokio::time::Instant,
    ) -> tokio::time::Instant {
        let now = tokio::time::Instant::now();
        if now < self.next || now >= deadline {
            return deadline;
        }
        self.next = now + Duration::from_secs(1);
        let path = self.path.clone();
        let mut sample = self
            .in_flight
            .take()
            .unwrap_or_else(|| tokio::task::spawn_blocking(move || Self::sample(&path)));
        let count = match tokio::time::timeout_at(deadline.min(self.next), &mut sample).await {
            Ok(Ok(Some(count))) => count,
            Ok(_) => return deadline,
            Err(_elapsed) => {
                self.in_flight = Some(sample);
                return deadline;
            }
        };
        self.renew(start, deadline, count)
    }

    fn renew(
        &mut self,
        start: tokio::time::Instant,
        deadline: tokio::time::Instant,
        count: u64,
    ) -> tokio::time::Instant {
        let now = tokio::time::Instant::now();
        if now >= deadline || count <= self.high_water || count > MAX_MIGRATION_SECONDS {
            return deadline;
        }
        self.high_water = count;
        (now + LAUNCH_WINDOW).min(start + Duration::from_secs(MAX_MIGRATION_SECONDS))
    }
}

/// One launch's readiness allowance, shared by every product launcher.
/// Without a launch ID it is the fixed [`LAUNCH_WINDOW`]. With one, only the
/// elected child's advancing migration renews it, never past the absolute cap.
pub(crate) struct LaunchDeadline {
    start: tokio::time::Instant,
    deadline: tokio::time::Instant,
    watch: Option<MigrationWatch>,
}

impl LaunchDeadline {
    fn new(service_root: &Path, child_pid: u32, launch: Option<&MigrationLaunch>) -> Self {
        let start = tokio::time::Instant::now();
        Self {
            start,
            deadline: start + LAUNCH_WINDOW,
            watch: launch.map(|launch| MigrationWatch {
                path: service_root.join(format!(".migration-{child_pid}-{}", launch.as_str())),
                high_water: 0,
                next: start + Duration::from_secs(1),
                in_flight: None,
            }),
        }
    }

    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }

    pub(crate) fn expired(&self) -> bool {
        tokio::time::Instant::now() >= self.deadline
    }

    /// When the caller should next offer renewal; never after the deadline.
    pub(crate) fn wake(&self) -> tokio::time::Instant {
        self.watch
            .as_ref()
            .map_or(self.deadline, |watch| watch.next.min(self.deadline))
    }

    /// Extend the deadline only if the elected child advanced since the
    /// last sample. Expiry is final: an expired deadline never renews.
    pub(crate) async fn renew(&mut self) {
        if let Some(watch) = &mut self.watch {
            self.deadline = watch.refresh(self.start, self.deadline).await;
        }
    }

    pub(crate) fn waited(&self) -> Duration {
        self.start.elapsed()
    }
}

impl ServiceDiscovery {
    /// The readiness allowance for `child_pid`, renewed by `launch`'s progress.
    pub(crate) fn launch_deadline(
        &self,
        child_pid: u32,
        launch: Option<&MigrationLaunch>,
    ) -> LaunchDeadline {
        LaunchDeadline::new(&self.service_root, child_pid, launch)
    }

    /// The one launch-window wait: poll for `child_pid`'s own attributed
    /// readiness, checking `child_alive` before every poll, until
    /// [`LAUNCH_WINDOW`] expires. With `launch`, the child's advancing
    /// migration renews the window, up to an absolute cap. `Exited` ends the
    /// wait at once (the status read already reaped the child);
    /// `StatusFailed` ends it for the caller to kill and reap. Pending
    /// backoffs and in-flight probes are both cut at the deadline; one final
    /// liveness sample decides the report there.
    pub async fn await_child_readiness<F>(
        &self,
        child_pid: u32,
        mut child_alive: F,
        launch: Option<&MigrationLaunch>,
    ) -> Result<DiscoveredService, ReadinessWait>
    where
        F: FnMut() -> ChildLiveness,
    {
        let mut window = self.launch_deadline(child_pid, launch);
        let mut polls = 0u16;
        let mut last_pending: Option<DiscoveryError> = None;
        loop {
            if window.expired() {
                return Err(windowed(
                    child_alive,
                    LaunchWindowObservation {
                        waited: window.waited(),
                        polls,
                        last_pending,
                    },
                ));
            }
            match child_alive() {
                ChildLiveness::Alive => {}
                ChildLiveness::Exited(message) => return Err(ReadinessWait::Child(message)),
                ChildLiveness::StatusFailed(message) => {
                    return Err(ReadinessWait::StatusFailed(message))
                }
            }
            // Anchor the probe at the deadline itself, not at the pre-liveness
            // sample, so a slow liveness check is never refunded.
            match tokio::time::timeout_at(window.deadline(), self.discover_for_child(child_pid))
                .await
            {
                Ok(Ok(service)) => {
                    // The probe's synchronous tail can finish past the deadline.
                    if window.expired() {
                        return Err(windowed(
                            child_alive,
                            LaunchWindowObservation {
                                waited: window.waited(),
                                polls,
                                last_pending,
                            },
                        ));
                    }
                    return Ok(service);
                }
                Ok(Err(error)) if error.is_launch_pending() => {
                    polls = polls.saturating_add(1);
                    last_pending = Some(error);
                    window.renew().await;
                    // Clamp the backoff to the deadline too.
                    let _clamped = tokio::time::timeout_at(
                        window.deadline(),
                        tokio::time::sleep(LAUNCH_POLL_INTERVAL),
                    )
                    .await;
                }
                Ok(Err(error)) => return Err(ReadinessWait::Discovery(error)),
                Err(_elapsed) => {
                    return Err(windowed(
                        child_alive,
                        LaunchWindowObservation {
                            waited: window.waited(),
                            polls,
                            last_pending,
                        },
                    ))
                }
            }
        }
    }

    pub fn verify_child_owner(
        registration: &RegistrationRecord,
        expected_pid: u32,
    ) -> Result<(), DiscoveryError> {
        let found = registration.owner().pid().value();
        if found == expected_pid {
            Ok(())
        } else {
            Err(DiscoveryError::ChildOwnerMismatch {
                expected: expected_pid,
                found,
            })
        }
    }

    pub fn try_new(
        service_root: impl Into<PathBuf>,
        expected_version: impl Into<String>,
    ) -> Result<Self, DiscoveryError> {
        let expected_version = expected_version.into();
        if expected_version.is_empty() || expected_version.len() > 1_024 {
            return Err(DiscoveryError::InvalidVersion);
        }
        Ok(Self {
            service_root: service_root.into(),
            expected_version,
        })
    }

    pub async fn discover(&self) -> Result<DiscoveredService, DiscoveryError> {
        self.discover_inner(None).await
    }

    pub async fn discover_for_child(
        &self,
        expected_pid: u32,
    ) -> Result<DiscoveredService, DiscoveryError> {
        self.discover_inner(Some(expected_pid)).await
    }

    async fn discover_inner(
        &self,
        expected_pid: Option<u32>,
    ) -> Result<DiscoveredService, DiscoveryError> {
        // Everything before the health probe yields is synchronous and
        // byte-bounded; the launch deadline cannot cut it (see LAUNCH_WINDOW).
        let registration_path = self.service_root.join("registration");
        let policy = LockAttemptPolicy::new(1)
            .ok_or_else(|| DiscoveryError::Registration("zero lock attempt bound".to_owned()))?;
        let store = FileRegistrationStore::new(&registration_path, policy);
        let first_bytes = store
            .read()
            .map_err(|error| DiscoveryError::Registration(error.to_string()))?
            .ok_or(DiscoveryError::Absent)?;
        let first = RegistrationRecord::decode(&first_bytes)
            .map_err(|error| DiscoveryError::Registration(error.to_string()))?;
        if first.version().as_str() != self.expected_version {
            return Err(DiscoveryError::IncompatibleProtocol);
        }
        if let Some(expected) = expected_pid {
            Self::verify_child_owner(&first, expected)?;
        }

        let ready_path = self.service_root.join("serve-ready.json");
        let first_ready_bytes = read_regular(&ready_path, MAX_READY_RECEIPT_BYTES)?
            .ok_or(DiscoveryError::ReadyAbsent)?;
        let ready: ReadyReceipt = serde_json::from_slice(&first_ready_bytes)
            .map_err(|_| DiscoveryError::ReadyMismatch)?;
        if !ready.matches(&first) {
            return Err(DiscoveryError::ReadyMismatch);
        }

        let credential = read_credential(&self.service_root.join("basic.credential"))?;
        let expectation = HealthExpectation::new(first.owner().clone(), ready.build.clone())
            .map_err(|error| DiscoveryError::Stale(error.to_string()))?;
        let probe = AuthenticatedHealthProbe::new(
            credential.username.clone(),
            credential.secret.clone(),
            expectation,
        )
        .map_err(|error| DiscoveryError::Stale(error.to_string()))?;
        probe
            .probe()
            .await
            .map_err(|error| DiscoveryError::Stale(error.to_string()))?;

        let second_bytes = store
            .read()
            .map_err(|error| DiscoveryError::Registration(error.to_string()))?
            .ok_or(DiscoveryError::SplitBrain)?;
        let second_ready_bytes = read_regular(&ready_path, MAX_READY_RECEIPT_BYTES)?
            .ok_or(DiscoveryError::SplitBrain)?;
        if first_bytes != second_bytes || first_ready_bytes != second_ready_bytes {
            return Err(DiscoveryError::SplitBrain);
        }
        Ok(DiscoveredService {
            registration: first,
            credential,
            build: ready.build,
        })
    }
}

impl ClientCredential {
    pub fn read(path: &Path) -> Result<Self, DiscoveryError> {
        read_credential(path)
    }

    pub(crate) fn parts(&self) -> (&str, &str) {
        (&self.username, &self.secret)
    }
}

fn read_credential(path: &Path) -> Result<ClientCredential, DiscoveryError> {
    let bytes =
        read_regular(path, MAX_CREDENTIAL_BYTES)?.ok_or_else(|| DiscoveryError::Unreadable {
            path: path.to_path_buf(),
            kind: std::io::ErrorKind::NotFound,
        })?;
    if bytes.contains(&b'\r') {
        return Err(DiscoveryError::Credential);
    }
    let text = core::str::from_utf8(&bytes).map_err(|_| DiscoveryError::Credential)?;
    if text.lines().count() != 1 {
        return Err(DiscoveryError::Credential);
    }
    let line = text.strip_suffix('\n').unwrap_or(text);
    let (username, secret) = line.split_once(':').ok_or(DiscoveryError::Credential)?;
    if username.is_empty() || username.len() > 128 || secret.is_empty() || secret.len() > 256 {
        return Err(DiscoveryError::Credential);
    }
    Ok(ClientCredential {
        username: username.to_owned(),
        secret: secret.to_owned(),
    })
}

fn read_regular(path: &Path, maximum: usize) -> Result<Option<Vec<u8>>, DiscoveryError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(DiscoveryError::Unreadable {
                path: path.to_path_buf(),
                kind: error.kind(),
            })
        }
    };
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(DiscoveryError::NotRegular {
            path: path.to_path_buf(),
        });
    }
    if metadata.len() > maximum as u64 {
        return Err(DiscoveryError::Unreadable {
            path: path.to_path_buf(),
            kind: std::io::ErrorKind::InvalidData,
        });
    }
    let capacity = usize::try_from(metadata.len()).map_err(|_| DiscoveryError::Unreadable {
        path: path.to_path_buf(),
        kind: std::io::ErrorKind::InvalidData,
    })?;
    let mut bytes = Vec::with_capacity(capacity);
    File::open(path)
        .and_then(|file| file.take(maximum as u64 + 1).read_to_end(&mut bytes))
        .map_err(|error| DiscoveryError::Unreadable {
            path: path.to_path_buf(),
            kind: error.kind(),
        })?;
    if bytes.len() > maximum {
        return Err(DiscoveryError::Unreadable {
            path: path.to_path_buf(),
            kind: std::io::ErrorKind::InvalidData,
        });
    }
    Ok(Some(bytes))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadyReceipt {
    schema: String,
    operation: String,
    service_slot: String,
    service_instance: String,
    environment: String,
    service_generation: u64,
    pid: u32,
    observed_endpoint: String,
    serve_window_ms: u64,
    build: String,
}

impl ReadyReceipt {
    fn matches(&self, registration: &RegistrationRecord) -> bool {
        let owner = registration.owner();
        grapt_api::product_health::accepts_product_ready_schema(&self.schema)
            && self.operation == "serve"
            && self.service_slot == owner.slot().as_str()
            && self.service_instance == owner.instance().as_str()
            && self.environment == owner.environment().as_str()
            && self.service_generation == owner.generation().value()
            && self.pid == owner.pid().value()
            && self.observed_endpoint == owner.endpoint().as_str()
            && self.serve_window_ms > 0
            && !self.build.is_empty()
            && self.build.len() <= 1_024
    }
}

/// The window refusal: the still-alive child stated first, then what the
/// window ended on - the last pending probe's refusal, or that no probe
/// completed. The exit class stays [`ExitClass::Child`](crate::ExitClass::Child): the child was alive
/// at the deadline and is reaped here, distinct from a service that never
/// stood up at all (`ExitClass::Discovery`).
pub(crate) fn window_refusal(
    core_text: &str,
    child_pid: u32,
    observation: &LaunchWindowObservation,
) -> String {
    let waited = observation.waited.as_secs();
    let alive = format!(
        "the service is still starting (slow disk?): waited {waited}s; process {child_pid} alive"
    );
    match observation.last_pending() {
        Some(last) => format!(
            "{alive}; {core_text} ({} polls; last probe: {last})",
            observation.polls()
        ),
        None => format!("{alive}; {core_text} (no probe saw the child publishing)"),
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_advancing_work_extends_the_deadline_and_stalls_expire() -> std::io::Result<()> {
        let root = crate::testfs::ScratchDir::new("launch-observation")?;
        let start = tokio::time::Instant::now();
        let mut watch = MigrationWatch {
            path: root.join("progress"),
            high_water: 0,
            next: start,
            in_flight: None,
        };
        let file = File::create_new(&watch.path)?;
        file.set_len(2)?;
        assert_eq!(MigrationWatch::sample(&watch.path), None);
        file.lock()?;
        assert_eq!(MigrationWatch::sample(&watch.path), Some(2));
        let mut deadline = start + LAUNCH_WINDOW;
        for count in [2, 3] {
            tokio::time::advance(Duration::from_secs(24)).await;
            deadline = watch.renew(start, deadline, count);
            assert_eq!(deadline, tokio::time::Instant::now() + LAUNCH_WINDOW);
        }
        tokio::time::advance(Duration::from_secs(20)).await;
        for count in [2, 3, u64::MAX] {
            assert_eq!(watch.renew(start, deadline, count), deadline);
        }
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(watch.renew(start, deadline, 4), deadline);
        // A process forked meanwhile can share this open file until it
        // execs; releasing the lock explicitly does not depend on that.
        file.unlock()?;
        drop(file);
        assert_eq!(MigrationWatch::sample(&watch.path), None);
        Ok(())
    }

    /// `grapt service start` and embedded `serve-terminal` share this wait.
    #[tokio::test(start_paused = true)]
    async fn a_supervised_launch_renews_only_on_its_own_advancing_record(
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let root = crate::testfs::ScratchDir::new("launch-renewal")?;
        std::fs::write(root.join("basic.credential"), b"test:test\n")?;
        let discovery = ServiceDiscovery::try_new(root.to_path_buf(), env!("CARGO_PKG_VERSION"))?;
        let pid = std::process::id();
        let launch = MigrationLaunch::mint()?;
        let record = File::create_new(root.join(format!(".migration-{pid}-{}", launch.0)))?;
        record.lock()?;
        let grower = record.try_clone()?;
        let growth = tokio::spawn(async move {
            for count in 1..=4 {
                tokio::time::sleep(Duration::from_secs(20)).await;
                grower.set_len(count)?;
            }
            std::io::Result::Ok(())
        });
        let waited = |result: Result<DiscoveredService, ReadinessWait>| match result {
            Err(ReadinessWait::Window(observation)) => Ok(observation.waited.as_secs()),
            other => Err(format!("expected the window to expire: {other:?}")),
        };
        let renewed = discovery
            .await_child_readiness(pid, || ChildLiveness::Alive, Some(&launch))
            .await;
        growth.await??;
        // Last advance at 80s; the window then runs its own 30s.
        assert!((110..=112).contains(&waited(renewed)?));
        // A launch without an ID, or another launch's ID, is the fixed window.
        let other = MigrationLaunch::mint()?;
        for launch in [None, Some(&other)] {
            let grower = record.try_clone()?;
            let growth = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                grower.set_len(100)
            });
            let fixed = discovery
                .await_child_readiness(pid, || ChildLiveness::Alive, launch)
                .await;
            growth.await??;
            assert_eq!(waited(fixed)?, LAUNCH_WINDOW.as_secs());
        }
        Ok(())
    }
}
