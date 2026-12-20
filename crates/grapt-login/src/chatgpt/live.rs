//! Account-pinned renewal for a running provider owner.
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{atomic::Ordering, Arc};

use super::*;

// Renew before a bounded token request plus a provider response-head wait can
// consume the remaining lifetime. This is a scheduling margin, not token grace.
const LIVE_AHEAD_MILLIS: i64 = 60_000;

fn fingerprint(tokens: &Tokens) -> [u8; 32] {
    crate::renewal::fingerprint(&tokens.access, &tokens.refresh)
}

/// A managed profile admits renewal and takes its file owner in one
/// synchronous critical section. Busy owners are retried outside that section.
pub trait SignInLockAuthority: Send + Sync {
    fn try_own(&self, profile: &Path, files: &SignInFiles) -> std::io::Result<SignInFileLock>;
}
struct SessionLock {
    _ordinary: Option<std::fs::File>,
    _managed: Option<SignInFileLock>,
}

/// One running profile's original ChatGPT account. A changed account is never
/// adopted, even if another process signed in successfully into the same path.
#[allow(
    missing_debug_implementations,
    reason = "the sign-in owner retains credential material"
)]
pub struct Session {
    profile: PathBuf,
    account: String,
    opened_expiry: Timestamp,
    history: RenewalHistory,
    status: Arc<GrantStatus>,
    known_access: zeroize::Zeroizing<String>,
    root_identity: Arc<same_file::Handle>,
    files: SignInFiles,
    lock_authority: Option<Arc<dyn SignInLockAuthority>>,
}

impl Session {
    pub fn open(profile: &Path, account: &str) -> Result<Option<Self>, SignInError> {
        Self::open_with_files(profile, account, SignInFiles::legacy())
    }

    pub fn open_with_files(
        profile: &Path,
        account: &str,
        files: SignInFiles,
    ) -> Result<Option<Self>, SignInError> {
        let metadata =
            std::fs::symlink_metadata(profile).map_err(|_| SignInError::ProfileChanged)?;
        if !metadata.is_dir() || linked(&metadata) {
            return Err(SignInError::ProfileChanged);
        }
        let profile = std::fs::canonicalize(profile).map_err(|_| SignInError::ProfileChanged)?;
        let root_identity =
            same_file::Handle::from_path(&profile).map_err(|_| SignInError::ProfileChanged)?;
        if files.is_legacy() && !requires_renewal(&profile)? {
            return Ok(None);
        }
        let current = files.load(&profile)?.ok_or(SignInError::Unfinished)?;
        if current.account != account {
            return Err(SignInError::AccountChanged);
        }
        let session = Self {
            profile,
            account: current.account,
            opened_expiry: current.expires_at,
            history: RenewalHistory::default(),
            status: Arc::default(),
            known_access: zeroize::Zeroizing::new(current.access),
            root_identity: Arc::new(root_identity),
            files,
            lock_authority: None,
        };
        session.validate_root()?;
        Ok(Some(session))
    }

    /// Expiry of the generation inspected when opening this session.
    pub fn opened_expiry(&self) -> Timestamp {
        self.opened_expiry
    }

    pub fn with_history(mut self, history: RenewalHistory) -> Self {
        self.history = history;
        self
    }

    pub fn grant_status(&self) -> Arc<GrantStatus> {
        self.status.clone()
    }

    pub fn with_lock_authority(mut self, authority: Arc<dyn SignInLockAuthority>) -> Self {
        self.lock_authority = Some(authority);
        self
    }
    async fn own(&self) -> Result<SessionLock, SignInError> {
        let Some(authority) = &self.lock_authority else {
            return own_files(&self.profile, &self.files)
                .await
                .map(|file| SessionLock {
                    _ordinary: Some(file),
                    _managed: None,
                });
        };
        let deadline = tokio::time::Instant::now() + LOCK_ALLOWANCE;
        loop {
            match authority.try_own(&self.profile, &self.files) {
                Ok(owner) => {
                    return Ok(SessionLock {
                        _ordinary: None,
                        _managed: Some(owner),
                    })
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(LOCK_POLL).await
                }
                Err(error) => {
                    return Err(SignInError::Store(format!(
                        "sign-in admission refused: {:?}",
                        error.kind()
                    )))
                }
            }
        }
    }

    fn validate_root(&self) -> Result<(), SignInError> {
        validate_root(&self.profile, &self.root_identity)
    }

    fn current(&self) -> Result<Tokens, SignInError> {
        self.validate_root()?;
        let current = self
            .files
            .load(&self.profile)?
            .ok_or(SignInError::Unfinished)?;
        self.validate_current(current)
    }

    fn validate_current(&self, current: Tokens) -> Result<Tokens, SignInError> {
        self.validate_root()?;
        if current.account != self.account {
            return Err(SignInError::AccountChanged);
        }
        Ok(current)
    }

    /// Transfer the signed-in generation and its locks to the grant owner
    /// before dispatch. Cancelling a waiter does not cancel that owner.
    async fn dispatch_refresh(
        &mut self,
        client: &reqwest::Client,
        issuer: &str,
        current: &Tokens,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
        writer: Option<crate::vault::OAuthRefreshWrite>,
        owner: &mut Option<SessionLock>,
    ) -> Result<RefreshOutcome, SignInError> {
        self.validate_root()?;
        // A permanent refusal belongs to the exact grant. Check the material
        // reread under the profile lock, including refresh-only rotations.
        self.status = self.history.observe(fingerprint(current)).await;
        // A response head may arrive while the vault writer is being acquired.
        if matches!(self.status.policy(), RefreshPolicy::Rejected) {
            return Ok(RefreshOutcome::Refused(SignInError::Malformed(
                "the stored ChatGPT sign-in",
            )));
        }
        let status = self.status.refused.load(Ordering::Acquire);
        if status != 0 {
            return Ok(RefreshOutcome::Refused(SignInError::Refused {
                what: "the ChatGPT token service",
                status,
                permanent_grant_failure: true,
            }));
        }
        let lock = owner.take().ok_or(SignInError::Unfinished)?;
        let client = client.clone();
        let issuer = issuer.to_owned();
        let current = current.clone();
        let profile = self.profile.clone();
        let root_identity = Arc::clone(&self.root_identity);
        let files = self.files.clone();
        let (outcome, lock) = tokio::spawn(async move {
            let renewed = match refresh(&client, &issuer, &current, clock.as_ref()).await {
                Ok(renewed) => renewed,
                Err(error) => return Ok((RefreshOutcome::Refused(error), lock)),
            };
            let updated = clock.now();
            tokio::task::spawn_blocking(move || {
                validate_root(&profile, &root_identity)?;
                let generation = fingerprint(&renewed);
                let access = zeroize::Zeroizing::new(renewed.access.clone());
                if let Some(writer) = writer {
                    // Admission checked the generation under this same sign-in
                    // lock. Installation needs that lock to advance the fence.
                    writer
                        .finish(renewed, updated)
                        .map_err(|error| SignInError::Store(error.to_string()))?;
                } else {
                    files.save(&profile, &renewed, updated)?;
                }
                Ok((RefreshOutcome::Rotated(access, generation), lock))
            })
            .await
            .map_err(refresh_task_failed)?
        })
        .await
        .map_err(refresh_task_failed)??;
        *owner = Some(lock);
        if let RefreshOutcome::Refused(SignInError::Refused {
            status,
            permanent_grant_failure: true,
            ..
        }) = &outcome
        {
            self.status.refused.store(*status, Ordering::Release);
        }
        if let RefreshOutcome::Rotated(_, generation) = &outcome {
            self.status = self.history.observe(*generation).await;
            self.status.pending();
        }
        Ok(outcome)
    }

    pub async fn prepare(
        &mut self,
        client: &reqwest::Client,
        issuer: &str,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
    ) -> Result<Renewal, SignInError> {
        self.prepare_with(client, issuer, clock, RefreshPolicy::Proactive, |renewal| {
            renewal
        })
        .await
    }

    /// Capture the provider snapshot while the same profile lock still guards
    /// account validation and renewal. The capture is synchronous and cannot
    /// leave a gap in which another sign-in replaces the derived token.
    /// An unaccepted replacement may be captured while valid, but cannot mint
    /// again merely because it falls inside the proactive renewal margin.
    pub async fn prepare_with<T>(
        &mut self,
        client: &reqwest::Client,
        issuer: &str,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
        policy: RefreshPolicy,
        capture: impl FnOnce(Renewal) -> T + Send,
    ) -> Result<T, SignInError> {
        self.prepare_with_async_capture(client, issuer, clock, policy, |renewal| async move {
            capture(renewal)
        })
        .await
    }

    /// Like [`Self::prepare_with`], but the capture may await, so callers can
    /// move synchronous source reads off the async worker thread. The profile
    /// lock is still held while the capture future runs.
    pub async fn prepare_with_async_capture<T, F, Fut>(
        &mut self,
        client: &reqwest::Client,
        issuer: &str,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
        policy: RefreshPolicy,
        capture: F,
    ) -> Result<T, SignInError>
    where
        F: FnOnce(Renewal) -> Fut + Send,
        Fut: Future<Output = T> + Send,
    {
        self.validate_root()?;
        let mut owner = Some(self.own().await?);
        let renewal = self
            .prepare_owned(
                client,
                issuer,
                clock,
                matches!(policy, RefreshPolicy::Rejected),
                match policy {
                    RefreshPolicy::Proactive => LIVE_AHEAD_MILLIS,
                    RefreshPolicy::OnExpiry | RefreshPolicy::Rejected => 0,
                },
                &mut owner,
            )
            .await?;
        Ok(capture(renewal).await)
    }

    pub async fn recover(
        &mut self,
        client: &reqwest::Client,
        issuer: &str,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
        allow_refresh: bool,
    ) -> Result<(), SignInError> {
        self.recover_with(client, issuer, clock, allow_refresh, || ())
            .await
    }

    /// Reload, optionally renew, and capture under one cross-process lock.
    pub async fn recover_with<T>(
        &mut self,
        client: &reqwest::Client,
        issuer: &str,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
        allow_refresh: bool,
        capture: impl FnOnce() -> T + Send,
    ) -> Result<T, SignInError> {
        self.recover_with_async_capture(client, issuer, clock, allow_refresh, || async move {
            capture()
        })
        .await
    }

    /// Like [`Self::recover_with`], but the capture may await, so callers can
    /// move synchronous source reads off the async worker thread. The profile
    /// lock is still held while the capture future runs.
    pub async fn recover_with_async_capture<T, F, Fut>(
        &mut self,
        client: &reqwest::Client,
        issuer: &str,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
        allow_refresh: bool,
        capture: F,
    ) -> Result<T, SignInError>
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = T> + Send,
    {
        self.validate_root()?;
        let mut owner = Some(self.own().await?);
        self.recover_owned(client, issuer, clock, allow_refresh, &mut owner)
            .await?;
        Ok(capture().await)
    }

    /// Re-read under the existing cross-process lock before deciding to mint.
    /// An interrupted state-to-credential projection is repaired here too.
    async fn prepare_owned(
        &mut self,
        client: &reqwest::Client,
        issuer: &str,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
        rejected: bool,
        ahead_millis: i64,
        owner: &mut Option<SessionLock>,
    ) -> Result<Renewal, SignInError> {
        let current = self.current()?;
        self.status = self.history.observe(fingerprint(&current)).await;
        let now = clock.now().as_millis();
        let (rejected, ahead_millis) = match self.status.policy() {
            RefreshPolicy::Rejected => (true, 0),
            RefreshPolicy::OnExpiry => (false, 0),
            RefreshPolicy::Proactive => (
                rejected && current.access == *self.known_access,
                ahead_millis,
            ),
        };
        if rejected && current.expires_at.as_millis() <= now {
            return Err(SignInError::Expired(Box::new(SignInError::Malformed(
                "the stored ChatGPT sign-in",
            ))));
        }
        if rejected || current.expires_at.as_millis().saturating_sub(now) > ahead_millis {
            self.files.project(&self.profile, &current)?;
            self.known_access = zeroize::Zeroizing::new(current.access);
            return Ok(Renewal::Current);
        }
        self.files.check_refresh(issuer)?;
        // Vault preparation checks the storage binding and generation.
        // Failures here are never token expiry or issuer unavailability.
        let (writer, current) = match self.files.prepare_refresh(&self.profile).await? {
            Some((writer, current)) => (Some(writer), self.validate_current(current)?),
            None => (None, current),
        };
        if current
            .expires_at
            .as_millis()
            .saturating_sub(clock.now().as_millis())
            > ahead_millis
        {
            self.known_access = zeroize::Zeroizing::new(current.access);
            return Ok(Renewal::Current);
        }
        match self
            .dispatch_refresh(client, issuer, &current, clock.clone(), writer, owner)
            .await?
        {
            RefreshOutcome::Rotated(access, _) => {
                self.known_access = access;
                Ok(Renewal::Refreshed)
            }
            RefreshOutcome::Refused(SignInError::AccountChanged) => {
                Err(SignInError::AccountChanged)
            }
            RefreshOutcome::Refused(error)
                if current.expires_at.as_millis() > clock.now().as_millis() =>
            {
                self.validate_root()?;
                self.files.project(&self.profile, &current)?;
                self.known_access = zeroize::Zeroizing::new(current.access);
                Ok(Renewal::Deferred(error))
            }
            RefreshOutcome::Refused(error) => Err(SignInError::Expired(Box::new(error))),
        }
    }

    /// Reload a rotated generation first; only the credential owner may then
    /// mint a replacement. The caller separately proves that the installed
    /// provider credential changed before allowing another physical attempt.
    async fn recover_owned(
        &mut self,
        client: &reqwest::Client,
        issuer: &str,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
        allow_refresh: bool,
        owner: &mut Option<SessionLock>,
    ) -> Result<(), SignInError> {
        let prepared = if allow_refresh {
            self.files.prepare_refresh(&self.profile).await?
        } else {
            None
        };
        let (writer, current) = match prepared {
            Some((writer, current)) => (Some(writer), self.validate_current(current)?),
            None => (None, self.current()?),
        };
        self.status = self.history.observe(fingerprint(&current)).await;
        if current.access.as_str() != self.known_access.as_str() {
            if current.expires_at.as_millis() <= clock.now().as_millis() {
                return Err(SignInError::Expired(Box::new(SignInError::Malformed(
                    "the stored ChatGPT sign-in",
                ))));
            }
            self.files.project(&self.profile, &current)?;
            self.known_access = zeroize::Zeroizing::new(current.access);
            return Ok(());
        }
        if !allow_refresh || !matches!(self.status.policy(), RefreshPolicy::Proactive) {
            self.files.project(&self.profile, &current)?;
            return Ok(());
        }
        self.files.check_refresh(issuer)?;
        match self
            .dispatch_refresh(client, issuer, &current, clock, writer, owner)
            .await?
        {
            RefreshOutcome::Rotated(access, _) => {
                self.known_access = access;
                Ok(())
            }
            RefreshOutcome::Refused(error) => Err(error),
        }
    }

    /// Direct service launches apply the same proactive margin as CLI starts.
    pub async fn prepare_startup(
        &mut self,
        client: &reqwest::Client,
        issuer: &str,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
    ) -> Result<Renewal, SignInError> {
        self.validate_root()?;
        let mut owner = Some(self.own().await?);
        #[cfg(windows)]
        if self.files.is_legacy() {
            migration::recover(&self.profile).map_err(migration_error)?;
            let current = self.current()?;
            migration::migrate(&self.profile, &current).map_err(migration_error)?;
        }
        self.prepare_owned(
            client,
            issuer,
            clock,
            false,
            i64::try_from(REFRESH_AHEAD.as_millis()).unwrap_or(i64::MAX),
            &mut owner,
        )
        .await
    }

    /// Check an optional account at start without contacting its issuer.
    /// The stored sign-in, its vault binding, account and refresh destination
    /// are verified under the same owner as renewal. Whether the access token
    /// is still usable is returned; an expired one is renewed by its first
    /// request, whose ordinary client can never cut off a rotated grant.
    pub async fn check_startup(
        &mut self,
        issuer: &str,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
    ) -> Result<bool, SignInError> {
        self.validate_root()?;
        let _owner = self.own().await?;
        #[cfg(windows)]
        if self.files.is_legacy() {
            migration::recover(&self.profile).map_err(migration_error)?;
            let current = self.current()?;
            migration::migrate(&self.profile, &current).map_err(migration_error)?;
        }
        let current = self.current()?;
        self.files.check_refresh(issuer)?;
        self.status = self.history.observe(fingerprint(&current)).await;
        if current.expires_at.as_millis() <= clock.now().as_millis() {
            return Ok(false);
        }
        self.files.project(&self.profile, &current)?;
        self.known_access = zeroize::Zeroizing::new(current.access);
        Ok(true)
    }
}

enum RefreshOutcome {
    Rotated(zeroize::Zeroizing<String>, [u8; 32]),
    Refused(SignInError),
}

fn refresh_task_failed(error: tokio::task::JoinError) -> SignInError {
    SignInError::Store(format!("rotated credential owner did not finish: {error}"))
}

fn validate_root(profile: &Path, identity: &same_file::Handle) -> Result<(), SignInError> {
    let metadata = std::fs::symlink_metadata(profile).map_err(|_| SignInError::ProfileChanged)?;
    if !metadata.is_dir() || linked(&metadata) {
        return Err(SignInError::ProfileChanged);
    }
    let current = same_file::Handle::from_path(profile).map_err(|_| SignInError::ProfileChanged)?;
    if &current != identity {
        return Err(SignInError::ProfileChanged);
    }
    Ok(())
}

fn linked(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}
