//! Direct service starts own ChatGPT renewal, independently of CLI adapters.
use std::{path::Path, sync::Arc};

use grapt_login::chatgpt::{self, Renewal, Session};
use grapt_store::SystemClock;

use crate::product_refusal::ProductRefusal;

/// The identity checked before network I/O must remain primary through
/// platform preparation, including a handover that reopens the profile.
pub(crate) struct StartupRenewal {
    provider: grapt_types::ProviderId,
    account: grapt_types::AccountId,
    version: grapt_types::CredentialVersion,
    expired: Vec<ExpiredSignIn>,
    histories: crate::providers::generation::RenewalHistories,
}

struct ExpiredSignIn {
    provider: grapt_types::ProviderId,
    account: grapt_types::AccountId,
    version: grapt_types::CredentialVersion,
    observed_at: grapt_types::Timestamp,
}

impl StartupRenewal {
    fn new(
        config: &grapt_platform::PublishedConfig,
        histories: crate::providers::generation::RenewalHistories,
    ) -> Self {
        let grant = config.credentials();
        Self {
            provider: grant.provider().clone(),
            account: grant.account().clone(),
            version: grant.version().clone(),
            expired: Vec::new(),
            histories,
        }
    }

    pub(crate) fn apply(
        &self,
        parts: &mut grapt_platform::PlatformProviderParts,
    ) -> Result<grapt_platform::SecondaryAccounts, ProductRefusal> {
        let primary = parts
            .targets()
            .issue()
            .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
        if primary.provider() != &self.provider
            || primary.account() != &self.account
            || primary.credential_version() != &self.version
        {
            return Err(ProductRefusal::Platform(
                "the primary connection changed during sign-in renewal; restart Grapt".into(),
            ));
        }
        let secondary = parts.take_secondary_credentials();
        for expired in &self.expired {
            secondary
                .reconcile_expiry(
                    &expired.provider,
                    &expired.account,
                    &expired.version,
                    expired.observed_at,
                )
                .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
        }
        Ok(secondary)
    }

    pub(crate) fn into_histories(self) -> crate::providers::generation::RenewalHistories {
        self.histories
    }
}

pub(crate) fn before_start(
    root: &Path,
    expected_build: Option<&str>,
) -> Result<StartupRenewal, ProductRefusal> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| ProductRefusal::Compose(error.to_string()))?;
    // A grant a listing repair just renewed is the same grant startup checks
    // next: one history keeps it from being exchanged a second time.
    let mut histories = crate::providers::generation::RenewalHistories::default();
    let mut config = match grapt_platform::PublishedConfig::load_for_build(root, expected_build) {
        Ok(config) => config,
        Err(error) => {
            use crate::connection_setup::ConnectionSetup;
            // A pinned handover verifies its build before any network or
            // profile write. Otherwise a pending switch settles which account
            // is signed in before its missing listing is fetched again.
            if expected_build.is_some() || !ConnectionSetup::repairs_startup_listing(&error) {
                return Err(crate::installation::platform_refusal(error));
            }
            recover_pending_switch(root, &runtime)?;
            if !ConnectionSetup::repair_startup_listing(root, &error, &runtime, &mut histories)
                .map_err(|cause| {
                ProductRefusal::Platform(format!(
                    "cannot restore the missing ChatGPT model listing ({cause}). Check the connection or sign in again with grapt login"
                ))
            })? {
                return Err(crate::installation::platform_refusal(error));
            }
            grapt_platform::PublishedConfig::load_for_build(root, expected_build)
                .map_err(crate::installation::platform_refusal)?
        }
    };
    if recover_pending_switch(root, &runtime)? {
        // Explicit profiles see the recovered generation. Approved repository
        // profiles still consume their captured bytes and refuse a new account.
        config = grapt_platform::PublishedConfig::load_for_build(root, expected_build)
            .map_err(crate::installation::platform_refusal)?;
    }
    config
        .ensure_connection_store()
        .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
    if config.chatgpt_sign_ins().next().is_none() {
        return Ok(StartupRenewal::new(&config, histories));
    }
    let client = chatgpt::production_client()
        .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
    runtime.block_on(renew_with(
        root,
        &config,
        expected_build,
        &client,
        chatgpt::ISSUER,
        Arc::new(SystemClock),
        histories,
    ))
}

/// Finish an interrupted sign-in switch; whether there was one.
fn recover_pending_switch(
    root: &Path,
    runtime: &tokio::runtime::Runtime,
) -> Result<bool, ProductRefusal> {
    let pending = chatgpt::has_pending_switch(root).map_err(|error| {
        ProductRefusal::Platform(format!("sign-in recovery refused: {:?}", error.kind()))
    })?;
    if pending {
        runtime
            .block_on(chatgpt::recover_pending_switch(root))
            .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
    }
    Ok(pending)
}

/// Optional starts yield immediately to an active sign-in writer. Keep a
/// typed contention witness so no other storage error can be deferred.
struct OptionalAdmission {
    inner: Arc<dyn chatgpt::SignInLockAuthority>,
    busy: Arc<std::sync::atomic::AtomicBool>,
}

impl chatgpt::SignInLockAuthority for OptionalAdmission {
    fn try_own(
        &self,
        profile: &Path,
        files: &chatgpt::SignInFiles,
    ) -> std::io::Result<chatgpt::SignInFileLock> {
        match self.inner.try_own(profile, files) {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                self.busy.store(true, std::sync::atomic::Ordering::Relaxed);
                Err(std::io::Error::new(std::io::ErrorKind::TimedOut, error))
            }
            result => result,
        }
    }
}

#[cfg(test)]
pub(crate) async fn renew(
    root: &Path,
    config: &grapt_platform::PublishedConfig,
    expected_build: Option<&str>,
    client: &chatgpt::SignInClient,
    issuer: &str,
    clock: Arc<dyn grapt_types::ClockAuthority + Send + Sync>,
) -> Result<StartupRenewal, ProductRefusal> {
    renew_with(
        root,
        config,
        expected_build,
        client,
        issuer,
        clock,
        crate::providers::generation::RenewalHistories::default(),
    )
    .await
}

/// Startup renewal continuing `histories`, which a listing repair may have
/// advanced for a grant it renewed moments ago.
pub(crate) async fn renew_with(
    root: &Path,
    config: &grapt_platform::PublishedConfig,
    expected_build: Option<&str>,
    client: &chatgpt::SignInClient,
    issuer: &str,
    clock: Arc<dyn grapt_types::ClockAuthority + Send + Sync>,
    histories: crate::providers::generation::RenewalHistories,
) -> Result<StartupRenewal, ProductRefusal> {
    config
        .check_build(expected_build)
        .map_err(crate::installation::platform_refusal)?;
    let mut startup = StartupRenewal::new(config, histories);
    for (grant, files) in config.chatgpt_sign_ins() {
        let history =
            startup
                .histories
                .for_grant(grant.provider(), grant.account(), grant.version());
        let optional = grant.provider() != &startup.provider;
        let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut session = match open_session_with(root, grant, files, |authority| {
            if optional {
                Arc::new(OptionalAdmission {
                    inner: authority,
                    busy: Arc::clone(&busy),
                })
            } else {
                authority
            }
        }) {
            Ok(session) => session.with_history(history),
            Err(chatgpt::SignInError::Unfinished) if optional => {
                grapt_extensions::server_log::warn(left_behind(
                    grant.provider(),
                    &chatgpt::SignInError::Unfinished,
                ));
                continue;
            }
            Err(error) => return Err(ProductRefusal::Platform(error.to_string())),
        };
        if optional {
            // Never exchange an optional grant here. A rotating refresh token
            // is renewed by the account's first request, under the ordinary
            // client bounds, so a slow issuer delays neither start nor loses it.
            let usable = match session.check_startup(issuer, clock.clone()).await {
                Ok(usable) => usable,
                Err(error) if busy.load(std::sync::atomic::Ordering::Relaxed) => {
                    grapt_extensions::server_log::warn(left_behind(grant.provider(), &error));
                    false
                }
                Err(error) => return Err(ProductRefusal::Platform(error.to_string())),
            };
            if !usable {
                startup.expired.push(ExpiredSignIn {
                    provider: grant.provider().clone(),
                    account: grant.account().clone(),
                    version: grant.version().clone(),
                    observed_at: clock.now(),
                });
            }
            continue;
        }
        match session.prepare_startup(client, issuer, clock.clone()).await {
            Ok(Renewal::Deferred(error)) if !issuer_failure(&error) => {
                return Err(ProductRefusal::Platform(error.to_string()));
            }
            Ok(Renewal::Deferred(error)) => grapt_extensions::server_log::warn(format_args!(
                "grapt: ChatGPT renewal deferred; continuing with the current sign-in ({error})"
            )),
            Ok(_) => {}
            Err(error) => return Err(ProductRefusal::Platform(error.to_string())),
        }
    }
    Ok(startup)
}

/// Only issuer answers can defer the primary renewal. Invalid local state, a
/// different account, a retired generation or a mismatched destination refuse.
fn issuer_failure(error: &chatgpt::SignInError) -> bool {
    use chatgpt::SignInError;
    matches!(
        error,
        SignInError::Request(_) | SignInError::Refused { .. } | SignInError::TimedOut
    )
}

fn left_behind(provider: &grapt_types::ProviderId, error: &chatgpt::SignInError) -> String {
    format!(
        "grapt: the {} connection could not renew its ChatGPT sign-in ({error}); \
         Grapt started with the default connection. Sign in to it again with \
         grapt login, or remove it with grapt logout",
        provider.as_str()
    )
}

pub(crate) fn open_session_with(
    root: &Path,
    grant: &grapt_platform::CredentialGrant,
    files: &chatgpt::SignInFiles,
    wrap: impl FnOnce(
        std::sync::Arc<dyn chatgpt::SignInLockAuthority>,
    ) -> std::sync::Arc<dyn chatgpt::SignInLockAuthority>,
) -> Result<Session, chatgpt::SignInError> {
    let session = Session::open_with_files(root, grant.account().as_str(), files.clone())?
        .ok_or(chatgpt::SignInError::Unfinished)?;
    let authority = grant
        .sign_in_lock_authority(root)
        .map_err(|error| chatgpt::SignInError::Store(error.to_string()))?;
    Ok(match authority {
        Some(authority) => session.with_lock_authority(wrap(authority)),
        None => session,
    })
}
