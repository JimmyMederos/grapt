//! One serialized credential owner shared by ordinary and compaction attempts.
use std::sync::{Arc, Mutex};

use grapt_login::chatgpt::{self, Session, SignInClient};
use grapt_platform::{CredentialRefusal, ReloadableCredentialAuthority};
use grapt_provider::{
    CredentialOwner, CredentialRenewalFuture, CredentialRenewalRefusal, CredentialRevision,
    CurrentCredential, ProtocolFamily,
};
use grapt_types::ClockAuthority;

#[derive(Debug, thiserror::Error)]
pub(super) enum CredentialOpenError {
    #[error("{0}")]
    Source(#[from] CredentialRefusal),
    #[error("{0}")]
    SignIn(#[from] chatgpt::SignInError),
}

fn source_error(error: CredentialRefusal) -> CredentialRenewalRefusal {
    match error {
        CredentialRefusal::Absent | CredentialRefusal::EnvironmentAbsent { .. } => {
            CredentialRenewalRefusal::SourceAbsent
        }
        CredentialRefusal::RootMetadata(_)
        | CredentialRefusal::RootResolve(_)
        | CredentialRefusal::Metadata(_)
        | CredentialRefusal::Read(_) => CredentialRenewalRefusal::SourceUnreadable,
        CredentialRefusal::SourceChanged | CredentialRefusal::RootChanged => {
            CredentialRenewalRefusal::SourceChanged
        }
        CredentialRefusal::RenewalExhausted => CredentialRenewalRefusal::RevisionExhausted,
        CredentialRefusal::StaleCapability { .. } | CredentialRefusal::ForeignIssuance => {
            CredentialRenewalRefusal::CoordinatesChanged
        }
        CredentialRefusal::RootNotAbsolute
        | CredentialRefusal::RootNotDirectory
        | CredentialRefusal::RootLinked
        | CredentialRefusal::GoogleAdc(_)
        | CredentialRefusal::NotAFile
        | CredentialRefusal::SourceLinked
        | CredentialRefusal::SourceEscaped
        | CredentialRefusal::TooLarge { .. }
        | CredentialRefusal::Encoding
        | CredentialRefusal::Empty
        | CredentialRefusal::GrantPlacementMismatch
        | CredentialRefusal::GrantStorageMismatch
        | CredentialRefusal::RecordMismatch
        | CredentialRefusal::ProviderMismatch
        | CredentialRefusal::ProtocolMismatch
        | CredentialRefusal::RouteMismatch
        | CredentialRefusal::AccountMismatch
        | CredentialRefusal::VersionMismatch
        | CredentialRefusal::PlacementMismatch
        | CredentialRefusal::RenewalDisabled
        | CredentialRefusal::Vault(_)
        | CredentialRefusal::Capability(_) => CredentialRenewalRefusal::SourceInvalid,
    }
}

fn sign_in_error(error: chatgpt::SignInError) -> CredentialRenewalRefusal {
    match error {
        chatgpt::SignInError::AccountChanged => CredentialRenewalRefusal::AccountChanged,
        chatgpt::SignInError::Expired(_) => CredentialRenewalRefusal::Expired,
        chatgpt::SignInError::Unfinished => CredentialRenewalRefusal::SourceAbsent,
        chatgpt::SignInError::ProfileChanged => CredentialRenewalRefusal::CoordinatesChanged,
        chatgpt::SignInError::Request(_)
        | chatgpt::SignInError::Refused { .. }
        | chatgpt::SignInError::Malformed(_)
        | chatgpt::SignInError::TimedOut
        | chatgpt::SignInError::Store(_)
        | chatgpt::SignInError::Unreadable { .. }
        | chatgpt::SignInError::Damaged(..) => CredentialRenewalRefusal::Unavailable,
    }
}

fn vertex_error(error: grapt_login::vertex::VertexError) -> CredentialRenewalRefusal {
    match error {
        grapt_login::vertex::VertexError::Expired => CredentialRenewalRefusal::Expired,
        grapt_login::vertex::VertexError::Invalid => CredentialRenewalRefusal::SourceInvalid,
        _ => CredentialRenewalRefusal::Unavailable,
    }
}

#[cfg(test)]
mod tests;

struct SignIn {
    session: Session,
    client: SignInClient,
    issuer: String,
}

enum CloudSession {
    Vertex(grapt_login::vertex::Session),
    Watsonx(grapt_login::watsonx::Session),
}
impl CloudSession {
    async fn status(&self, history: &chatgpt::RenewalHistory) -> Arc<chatgpt::GrantStatus> {
        let access = match self {
            Self::Vertex(session) => session.token().access(),
            Self::Watsonx(session) => session.token().access(),
        };
        history.for_access(access).await
    }

    fn current(
        &self,
        source: &mut ReloadableCredentialAuthority,
    ) -> Result<CurrentCredential, CredentialRenewalRefusal> {
        match self {
            Self::Vertex(session) => source.current_vertex(session),
            Self::Watsonx(session) => source.current_watsonx(session),
        }
        .map_err(source_error)
    }
    async fn prepare(
        &mut self,
        clock: &(dyn ClockAuthority + Sync),
        allow: bool,
        force: bool,
    ) -> Result<bool, CredentialRenewalRefusal> {
        match self {
            Self::Vertex(session) => session
                .prepare(clock, allow, force)
                .await
                .map_err(vertex_error),
            Self::Watsonx(session) => {
                session
                    .prepare(clock, allow, force)
                    .await
                    .map_err(|e| match e {
                        grapt_login::watsonx::WatsonxError::Expired => {
                            CredentialRenewalRefusal::Expired
                        }
                        grapt_login::watsonx::WatsonxError::Invalid => {
                            CredentialRenewalRefusal::SourceInvalid
                        }
                        _ => CredentialRenewalRefusal::Unavailable,
                    })
            }
        }
    }
}
/// The reloadable source, shared so synchronous reads can move to a blocking
/// thread while the async owner keeps the sign-in/cloud sessions. Every read
/// goes through `spawn_blocking`; the custody semaphore already serializes
/// `current`/`recover`, so this mutex is never contended by async work.
type SourceHandle = Arc<Mutex<ReloadableCredentialAuthority>>;

fn lock_source(source: &SourceHandle) -> std::sync::MutexGuard<'_, ReloadableCredentialAuthority> {
    match source.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// `set_expired` stores one atomic flag: no filesystem, SQLite, or keyring
/// work, so a short guard on the async worker is safe.
fn set_expired(source: &SourceHandle, expired: bool) {
    lock_source(source).set_expired(expired);
}

/// Run one synchronous source operation on a blocking thread, holding a
/// `ProtectionBatch` for the duration. `ProtectionBatch::begin` holds no
/// thread-local or process-global state, so beginning it inside the blocking
/// closure preserves its semantics exactly.
async fn run_blocking_source<T>(
    source: SourceHandle,
    operation: impl FnOnce(&mut ReloadableCredentialAuthority) -> Result<T, CredentialRenewalRefusal>
        + Send
        + 'static,
) -> Result<T, CredentialRenewalRefusal>
where
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let _protection = grapt_login::profile_security::ProtectionBatch::begin()
            .map_err(|_| CredentialRenewalRefusal::Unavailable)?;
        operation(&mut lock_source(&source))
    })
    .await
    .map_err(|_| CredentialRenewalRefusal::Unavailable)?
}

async fn validate_dispatch_blocking(source: &SourceHandle) -> Result<(), CredentialRenewalRefusal> {
    run_blocking_source(source.clone(), |source| {
        source.validate_dispatch().map_err(source_error)
    })
    .await
}

async fn source_current_blocking(
    source: &SourceHandle,
) -> Result<CurrentCredential, CredentialRenewalRefusal> {
    run_blocking_source(source.clone(), |source| {
        source.current().map_err(source_error)
    })
    .await
}

/// Cloud renewal state for a provider that uses a managed cloud session.
/// If a blocking snapshot task fails (`JoinError`), ownership transitions to
/// `Faulted` so subsequent requests fail closed instead of falling back to
/// bare source reads without cloud renewal.
enum CloudState {
    None,
    Active(CloudSession),
    Faulted,
}

impl CloudState {
    fn is_configured(&self) -> bool {
        !matches!(self, Self::None)
    }

    fn active(&self) -> Result<&CloudSession, CredentialRenewalRefusal> {
        match self {
            Self::Active(cloud) => Ok(cloud),
            Self::None | Self::Faulted => Err(CredentialRenewalRefusal::Unavailable),
        }
    }

    fn active_mut(&mut self) -> Result<&mut CloudSession, CredentialRenewalRefusal> {
        match self {
            Self::Active(cloud) => Ok(cloud),
            Self::None | Self::Faulted => Err(CredentialRenewalRefusal::Unavailable),
        }
    }
}

/// Read the cloud session's current credential on a blocking thread.
/// Ownership moves to `CloudState::Faulted` while the blocking task runs and
/// returns to `Active` on normal join; a panicking or cancelled blocking task
/// leaves the cloud slot faulted so later calls fail closed.
async fn cloud_current_blocking(
    state: &mut State,
) -> Result<CurrentCredential, CredentialRenewalRefusal> {
    cloud_current_blocking_with(state, |cloud, source| cloud.current(source)).await
}

async fn cloud_current_blocking_with(
    state: &mut State,
    run: impl FnOnce(
            &CloudSession,
            &mut ReloadableCredentialAuthority,
        ) -> Result<CurrentCredential, CredentialRenewalRefusal>
        + Send
        + 'static,
) -> Result<CurrentCredential, CredentialRenewalRefusal> {
    let CloudState::Active(cloud) = std::mem::replace(&mut state.cloud, CloudState::Faulted) else {
        return Err(CredentialRenewalRefusal::Unavailable);
    };
    let source = state.source.clone();
    let joined = tokio::task::spawn_blocking(move || {
        let result = (|| {
            let _protection = grapt_login::profile_security::ProtectionBatch::begin()
                .map_err(|_| CredentialRenewalRefusal::Unavailable)?;
            run(&cloud, &mut lock_source(&source))
        })();
        (cloud, result)
    })
    .await;
    match joined {
        Ok((cloud, result)) => {
            state.cloud = CloudState::Active(cloud);
            result
        }
        Err(_) => Err(CredentialRenewalRefusal::Unavailable),
    }
}

struct State {
    source: SourceHandle,
    sign_in: Option<SignIn>,
    cloud: CloudState,
    history: chatgpt::RenewalHistory,
    response: Response,
}

#[derive(Clone)]
struct Response {
    revision: CredentialRevision,
    status: Arc<chatgpt::GrantStatus>,
}

impl Response {
    fn initial() -> Self {
        Self {
            revision: CredentialRevision::new(0),
            status: Arc::default(),
        }
    }
}

impl State {
    async fn bind(&mut self, revision: CredentialRevision) -> &chatgpt::GrantStatus {
        if let Some(sign_in) = &self.sign_in {
            self.response.status = sign_in.session.grant_status();
        } else if let CloudState::Active(cloud) = &self.cloud {
            self.response.status = cloud.status(&self.history).await;
        } else if revision != self.response.revision {
            self.response.status = Arc::default();
        }
        self.response.revision = revision;
        &self.response.status
    }
}

// Keep the last dispatched revision reachable while the worker owns State.
// No response callback waits for the profile lock, issuer, or persistence.
struct Slot {
    state: Option<State>,
    response: Response,
}

pub(super) struct LiveCredentials {
    state: Arc<Mutex<Slot>>,
    gate: Arc<tokio::sync::Semaphore>,
    clock: Arc<dyn ClockAuthority + Send + Sync>,
}

// One owned worker retains the slot through the bounded profile-lock wait and
// token request, including persistence if its caller times out or is cancelled.
// Taking and returning state use only short synchronous guards.
struct StateCustody {
    slot: Arc<Mutex<Slot>>,
    value: Option<State>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl Drop for StateCustody {
    fn drop(&mut self) {
        if let Some(state) = self.value.take() {
            let mut slot = match self.slot.lock() {
                Ok(slot) => slot,
                Err(poisoned) => poisoned.into_inner(),
            };
            slot.response = state.response.clone();
            slot.state = Some(state);
        }
    }
}

impl LiveCredentials {
    async fn acquire_state(&self) -> Result<StateCustody, CredentialRenewalRefusal> {
        let permit = self
            .gate
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| CredentialRenewalRefusal::Unavailable)?;
        let value = self
            .slot()
            .state
            .take()
            .ok_or(CredentialRenewalRefusal::Unavailable)?;
        Ok(StateCustody {
            slot: self.state.clone(),
            value: Some(value),
            _permit: permit,
        })
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        match self.state.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn new(state: State, clock: Arc<dyn ClockAuthority + Send + Sync>) -> Self {
        Self {
            state: Arc::new(Mutex::new(Slot {
                response: state.response.clone(),
                state: Some(state),
            })),
            gate: Arc::new(tokio::sync::Semaphore::new(1)),
            clock,
        }
    }

    pub(super) fn open(
        mut source: ReloadableCredentialAuthority,
        family: ProtocolFamily,
        history: chatgpt::RenewalHistory,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
    ) -> Result<Self, CredentialOpenError> {
        source.validate_source()?;
        // Establish the revision and the configured account before opening sign-in.
        let initial = source.current()?;
        let sign_in = if family == ProtocolFamily::ChatGptCodex {
            match source.chatgpt_sign_in() {
                Some((profile, files)) => {
                    let session = Session::open_with_files(
                        profile,
                        initial.credential.account().as_str(),
                        files.clone(),
                    )?
                    .ok_or(chatgpt::SignInError::Unfinished)?;
                    // A catalog-only republish can reopen the same expired
                    // account. A login opens a new, independently usable grant.
                    source.set_expired(session.opened_expiry() <= clock.now());
                    let session = match source.sign_in_lock_authority() {
                        Some(authority) => session.with_lock_authority(authority),
                        None => session,
                    };
                    Some(SignIn {
                        session: session.with_history(history.clone()),
                        client: chatgpt::production_client()?,
                        issuer: chatgpt::ISSUER.to_owned(),
                    })
                }
                None => None,
            }
        } else {
            None
        };
        let cloud = match family {
            ProtocolFamily::VertexGemini | ProtocolFamily::VertexAnthropic
                if !source.is_vertex_adc() =>
            {
                CloudState::Active(CloudSession::Vertex(source.vertex_session()?))
            }
            ProtocolFamily::WatsonxChat => {
                CloudState::Active(CloudSession::Watsonx(source.watsonx_session()?))
            }
            ProtocolFamily::VertexGemini
            | ProtocolFamily::VertexAnthropic
            | ProtocolFamily::GoogleGemini
            | ProtocolFamily::CohereChat
            | ProtocolFamily::OpenAiResponses
            | ProtocolFamily::ChatGptCodex
            | ProtocolFamily::AnthropicMessages
            | ProtocolFamily::OpenAiCompatible
            | ProtocolFamily::BedrockConverse => CloudState::None,
        };
        Ok(Self::new(
            State {
                source: Arc::new(Mutex::new(source)),
                sign_in,
                cloud,
                history,
                response: Response::initial(),
            },
            clock,
        ))
    }
}

async fn capture_recovery(
    state: &mut State,
    clock: &Arc<dyn ClockAuthority + Send + Sync>,
    allow_refresh: bool,
) -> Result<CurrentCredential, CredentialRenewalRefusal> {
    if state.cloud.is_configured() {
        cloud_current_blocking(state).await?;
        if allow_refresh {
            state
                .cloud
                .active_mut()?
                .prepare(clock.as_ref(), true, true)
                .await?;
        }
        return cloud_current_blocking(state).await;
    }
    let Some(sign_in) = state.sign_in.as_mut() else {
        return source_current_blocking(&state.source).await;
    };
    let source = state.source.clone();
    sign_in
        .session
        .recover_with_async_capture(
            &sign_in.client,
            &sign_in.issuer,
            clock.clone(),
            allow_refresh,
            move || {
                let source = source.clone();
                async move { source_current_blocking(&source).await }
            },
        )
        .await
        .map_err(sign_in_error)?
}

/// Capture the credential for one provider request. An unaccepted replacement
/// never mints again merely because it is inside the proactive margin. Once it
/// has actually expired it may renew, unless the provider rejected it: a
/// request lost before its response head observed nothing about it, and
/// refusing forever would leave every later prompt unable either to renew or
/// to reach the provider whose acceptance clears the guard.
async fn prepare_current(
    state: &mut State,
    clock: &Arc<dyn ClockAuthority + Send + Sync>,
) -> Result<(CurrentCredential, bool), CredentialRenewalRefusal> {
    if state.cloud.is_configured() {
        cloud_current_blocking(state).await?;
        let policy = state.cloud.active()?.status(&state.history).await.policy();
        let proactive = matches!(policy, chatgpt::RefreshPolicy::Proactive);
        let refreshed = match state
            .cloud
            .active_mut()?
            .prepare(clock.as_ref(), proactive, false)
            .await
        {
            Err(CredentialRenewalRefusal::Expired)
                if matches!(policy, chatgpt::RefreshPolicy::OnExpiry) =>
            {
                state
                    .cloud
                    .active_mut()?
                    .prepare(clock.as_ref(), true, false)
                    .await?
            }
            result => result?,
        };
        return Ok((cloud_current_blocking(state).await?, refreshed));
    }
    let Some(sign_in) = state.sign_in.as_mut() else {
        return Ok((source_current_blocking(&state.source).await?, false));
    };
    let source = state.source.clone();
    let (renewal, current) = sign_in
        .session
        .prepare_with_async_capture(
            &sign_in.client,
            &sign_in.issuer,
            clock.clone(),
            chatgpt::RefreshPolicy::Proactive,
            move |renewal| {
                let source = source.clone();
                async move { (renewal, source_current_blocking(&source).await) }
            },
        )
        .await
        .map_err(sign_in_error)?;
    Ok((current?, matches!(renewal, chatgpt::Renewal::Refreshed)))
}

impl CredentialOwner for LiveCredentials {
    fn current(&self) -> CredentialRenewalFuture<'_, CurrentCredential> {
        Box::pin(async move {
            let mut custody = self.acquire_state().await?;
            let clock = self.clock.clone();
            tokio::spawn(async move {
                let state = custody
                    .value
                    .as_mut()
                    .ok_or(CredentialRenewalRefusal::Unavailable)?;
                validate_dispatch_blocking(&state.source).await?;
                let (current, refreshed) = prepare_current(state, &clock).await?;
                set_expired(&state.source, false);
                let status = state.bind(current.revision).await;
                if refreshed {
                    status.pending();
                }
                Ok(current)
            })
            .await
            .map_err(|_| CredentialRenewalRefusal::Unavailable)?
        })
    }

    fn recover(&self, rejected: CredentialRevision) -> CredentialRenewalFuture<'_, bool> {
        Box::pin(async move {
            let mut custody = self.acquire_state().await?;
            let clock = self.clock.clone();
            tokio::spawn(async move {
                let state = custody
                    .value
                    .as_mut()
                    .ok_or(CredentialRenewalRefusal::Unavailable)?;
                validate_dispatch_blocking(&state.source).await?;
                let current = capture_recovery(state, &clock, false).await?;
                let status = state.bind(current.revision).await;
                if current.revision != rejected {
                    status.pending();
                    return Ok(true);
                }
                if !matches!(status.policy(), chatgpt::RefreshPolicy::Proactive) {
                    status.rejected();
                    return Ok(false);
                }
                if state.sign_in.is_none() && !state.cloud.is_configured() {
                    return Ok(false);
                }
                let replacement = capture_recovery(state, &clock, true).await?;
                set_expired(&state.source, false);
                let changed = replacement.revision != rejected;
                let status = state.bind(replacement.revision).await;
                if !changed {
                    status.reject_unchanged();
                } else {
                    status.pending();
                }
                Ok(changed)
            })
            .await
            .map_err(|_| CredentialRenewalRefusal::Unavailable)?
        })
    }

    fn rejected(&self, revision: CredentialRevision) {
        let slot = self.slot();
        if slot.response.revision == revision {
            slot.response.status.rejected();
        }
    }

    fn accepted(&self, revision: CredentialRevision) -> CredentialRenewalFuture<'_, ()> {
        let slot = self.slot();
        if slot.response.revision == revision {
            slot.response.status.accepted();
        }
        Box::pin(async { Ok(()) })
    }
}

/// One account's live owner, renewing through a loopback issuer, as a
/// fallback hop opens it. Test builds only.
#[cfg(test)]
pub(crate) fn open_with_issuer(
    source: ReloadableCredentialAuthority,
    history: chatgpt::RenewalHistory,
    client: chatgpt::SignInClient,
    issuer: &str,
) -> Result<Arc<dyn grapt_provider::CredentialOwner>, String> {
    let owner = LiveCredentials::open(
        source,
        ProtocolFamily::ChatGptCodex,
        history,
        Arc::new(grapt_store::SystemClock),
    )
    .map_err(|error| error.to_string())?;
    {
        let mut slot = owner.slot();
        let sign_in = slot
            .state
            .as_mut()
            .and_then(|state| state.sign_in.as_mut())
            .ok_or("the account has no ChatGPT sign-in")?;
        sign_in.client = client;
        sign_in.issuer = issuer.to_owned();
    }
    Ok(Arc::new(owner))
}
