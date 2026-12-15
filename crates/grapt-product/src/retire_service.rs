//! Authenticated offline retirement of one captured service registration.

use std::io::{IsTerminal, Read};
use std::path::Path;

use base64::Engine;
use grapt_api::auth_basic::{BasicAuthConfigError, BasicAuthError, BasicAuthVerifier};
use grapt_service::{
    ControlRefusal, RegistrationDecodeError, RegistrationRecord, ServiceController, StopOutcome,
};
use grapt_store::SystemClock;

use crate::product_refusal::ProductRefusal;
use crate::ready::ReadyReceiptRefusal;
use crate::{input, ready, startup};

const MAX_REGISTRATION_BYTES: usize = 8_512;
pub(crate) const RETIREMENT_SCHEMA: &str = "grapt.product.service-retirement.v1";

pub(crate) const HELP: &str = "usage: grapt-server retire-service --service <absolute-profile> --expected-registration <captured-record>\n\nRetire only the captured registration after its service has stopped. Supply the\nprofile's username:secret credential on stdin, never as an argument. A live\nservice, changed registration or foreign ready receipt refuses. No process is\nstarted or signaled, and no database is opened. An already-empty slot is an\nobservation, not proof that this invocation performed an earlier retirement.";

#[derive(Debug, thiserror::Error)]
pub(crate) enum RetireServiceError {
    #[error("{HELP}")]
    Usage,
    #[error("--service must name an absolute existing profile directory")]
    RelativeServicePath,
    #[error("--service must name a real profile directory")]
    InvalidServiceDirectory,
    #[error("retirement input must be a bounded regular file without links")]
    InvalidRegularFile,
    #[error("retirement input grew beyond its bound")]
    InputGrewBeyondBound,
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    DecodeRegistration(#[from] RegistrationDecodeError),
    #[error("pipe the profile username:secret credential to stdin; terminal entry is refused to avoid echoing it")]
    TerminalStdinRefused,
    #[error("credential stdin could not be read; supply one username:secret record")]
    CredentialStdinUnreadable,
    #[error("credential stdin exceeds its bound")]
    CredentialStdinBound,
    #[error("credential must be UTF-8")]
    CredentialNotUtf8,
    #[error("credential must be one username:secret record")]
    CredentialInvalidRecord,
    #[error("profile Basic credential is malformed")]
    MalformedProfileCredential,
    #[error("{0}")]
    BasicAuthConfig(BasicAuthConfigError),
    #[error("{0}")]
    BasicAuth(BasicAuthError),
    #[error("retirement could not acquire the service election: {0}; stop the owning service before retrying")]
    AcquireElection(#[source] Box<ProductRefusal>),
    #[error("{0}")]
    PublishedConfig(#[from] grapt_platform::ConfigPublicationError),
    #[error("{0}")]
    ServiceConfig(#[source] Box<ProductRefusal>),
    #[error("captured registration belongs to another profile slot or environment")]
    WrongOwnerScope,
    #[error("{0}")]
    Controller(#[from] ControlRefusal),
    #[error("{0}")]
    ReadyReceipt(#[from] ReadyReceiptRefusal),
    #[error("registration changed or is unreadable; capture the intended owner's registration before retrying")]
    RegistrationChanged,
    #[error("ready receipt retired={ready_retired}; registration release failed: {source}; retry with the same captured registration")]
    ReleaseFailed {
        ready_retired: bool,
        #[source]
        source: ControlRefusal,
    },
    #[error("registration release committed but readback failed: {0}; retry to observe the slot")]
    ReadbackFailed(#[source] ControlRefusal),
    #[error(
        "registration release committed but the slot is no longer empty; inspect the current owner"
    )]
    SlotNotEmptyAfterRelease,
    #[error("registration changed before release; the current registration was preserved")]
    RegistrationChangedBeforeRelease,
    #[error("registration disappeared before release; retry to observe the slot")]
    RegistrationDisappearedBeforeRelease,
    #[error("{0}")]
    ReceiptEncode(#[from] serde_json::Error),
}

pub(crate) fn run(arguments: &[String]) -> Result<String, RetireServiceError> {
    if arguments.len() != 4
        || arguments[0] != "--service"
        || arguments[2] != "--expected-registration"
        || arguments.iter().any(|value| {
            value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control)
        })
    {
        return Err(RetireServiceError::Usage);
    }
    let root = Path::new(&arguments[1]);
    if !root.is_absolute() {
        return Err(RetireServiceError::RelativeServicePath);
    }
    let metadata = std::fs::symlink_metadata(root)?;
    if !metadata.is_dir() || linked(&metadata) {
        return Err(RetireServiceError::InvalidServiceDirectory);
    }
    let root = root.canonicalize()?;
    let expected_bytes = read_regular(Path::new(&arguments[3]), MAX_REGISTRATION_BYTES)?;
    let expected = RegistrationRecord::decode(&expected_bytes)?;

    let header = read_credential_header()?;
    // Authenticate before election creates its lock file, then revalidate
    // under election so a credential rotation cannot leave old authority live.
    authenticate(&root, &header)?;

    let authority = startup::acquire(&root)
        .map_err(|error| RetireServiceError::AcquireElection(Box::new(error)))?;
    authenticate(&root, &header)?;
    // All supported product owners retain this election for their lifetime.
    // Holding it proves absence independently of numeric PID reuse and keeps
    // a successor out until the exact-byte release and readback finish.
    let published = grapt_platform::PublishedConfig::load(&root)?;
    let config = input::read_config(&root.join("service.conf"), published.build().as_str())
        .map_err(|error| RetireServiceError::ServiceConfig(Box::new(error)))?;
    let owner = expected.owner();
    if owner.slot().as_str() != config.slot || owner.environment().as_str() != config.environment {
        return Err(RetireServiceError::WrongOwnerScope);
    }
    let controller = ServiceController::new(
        owner.slot().clone(),
        owner.environment().clone(),
        &authority,
        &SystemClock,
    );
    let registration = root.join("registration");
    // Refuse special files before the controller's ordinary file read, which
    // assumes a cooperating profile and must not block on a FIFO here.
    match std::fs::symlink_metadata(&registration) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(RetireServiceError::Io(error)),
        Ok(_) => {
            read_regular(&registration, MAX_REGISTRATION_BYTES)?;
        }
    }
    let discovered = controller.discover()?;
    if discovered.bytes().is_none() {
        // The held election over an empty slot proves no owner remains, so a
        // ready receipt left here is an orphan.
        let ready_retired = ready::retire_orphan(&root)?;
        return receipt("slot_already_empty", &expected, false, ready_retired, None);
    }
    if discovered.bytes() != Some(expected_bytes.as_slice()) {
        return Err(RetireServiceError::RegistrationChanged);
    }
    let dead = ready::DeadPredecessor::observed_dead(owner.clone());
    match std::fs::symlink_metadata(root.join(ready::READY_RECEIPT_FILE)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(RetireServiceError::Io(error)),
        Ok(_) => {
            read_regular(&root.join(ready::READY_RECEIPT_FILE), 8192)?;
        }
    }
    // Retire ready custody first. If interrupted before the registration CAS,
    // a retry can finish using the same captured registration and absent ready
    // receipt; an empty slot can never retain this operation's old ready file.
    let ready_retired = ready::retire_dead_predecessor(&root, &dead)?;
    match controller.stop(&discovered, owner).map_err(|source| {
        RetireServiceError::ReleaseFailed {
            ready_retired,
            source,
        }
    })? {
        StopOutcome::Released { unlock_warning, .. } => {
            let observed = controller
                .discover()
                .map_err(RetireServiceError::ReadbackFailed)?;
            if observed.bytes().is_some() {
                return Err(RetireServiceError::SlotNotEmptyAfterRelease);
            }
            receipt(
                "released",
                &expected,
                true,
                ready_retired,
                unlock_warning.map(|warning| {
                    format!(
                        "registration committed; unlock failed: {:?}",
                        warning.error_kind()
                    )
                }),
            )
        }
        StopOutcome::LostRace { .. } | StopOutcome::NotTheOwner { .. } => {
            Err(RetireServiceError::RegistrationChangedBeforeRelease)
        }
        StopOutcome::SlotAlreadyEmpty => {
            Err(RetireServiceError::RegistrationDisappearedBeforeRelease)
        }
    }
}

fn read_credential_header() -> Result<String, RetireServiceError> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(RetireServiceError::TerminalStdinRefused);
    }
    let mut presented = Vec::new();
    stdin
        .lock()
        .take(387)
        .read_to_end(&mut presented)
        .map_err(|_| RetireServiceError::CredentialStdinUnreadable)?;
    if presented.len() > 386 {
        return Err(RetireServiceError::CredentialStdinBound);
    }
    let presented = credential_record(&presented)?;
    Ok(format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(presented)
    ))
}

fn authenticate(root: &Path, header: &str) -> Result<(), RetireServiceError> {
    let credential_bytes = read_regular(&root.join("basic.credential"), 256)?;
    let credential = credential_record(&credential_bytes)?;
    let (username, secret) = credential
        .split_once(':')
        .ok_or(RetireServiceError::MalformedProfileCredential)?;
    BasicAuthVerifier::new(username, secret)
        .map_err(RetireServiceError::BasicAuthConfig)?
        .verify(header.as_bytes())
        .map_err(RetireServiceError::BasicAuth)?;
    Ok(())
}

fn receipt(
    outcome: &str,
    expected: &RegistrationRecord,
    released: bool,
    ready_retired: bool,
    warning: Option<String>,
) -> Result<String, RetireServiceError> {
    let owner = expected.owner();
    Ok(serde_json::to_string(&serde_json::json!({
        "schema": RETIREMENT_SCHEMA, "outcome": outcome,
        "service_slot": owner.slot().as_str(), "service_instance": owner.instance().as_str(),
        "environment": owner.environment().as_str(), "generation": owner.generation().value(),
        "pid": owner.pid().value(), "endpoint": owner.endpoint().as_str(),
        "registration_released": released, "ready_receipt_retired": ready_retired,
        "unlock_warning": warning,
    }))?)
}

fn credential_record(bytes: &[u8]) -> Result<&str, RetireServiceError> {
    let text = std::str::from_utf8(bytes).map_err(|_| RetireServiceError::CredentialNotUtf8)?;
    let text = text.strip_suffix('\n').unwrap_or(text);
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(RetireServiceError::CredentialInvalidRecord);
    }
    Ok(text)
}

fn read_regular(path: &Path, maximum: usize) -> Result<Vec<u8>, RetireServiceError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Open the reparse point itself and prohibit replacement while held.
        options.custom_flags(0x0020_0000).share_mode(1);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || linked(&metadata) || metadata.len() > maximum as u64 {
        return Err(RetireServiceError::InvalidRegularFile);
    }
    let mut bytes = Vec::new();
    file.take(maximum as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > maximum {
        return Err(RetireServiceError::InputGrewBeyondBound);
    }
    Ok(bytes)
}

fn linked(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}
