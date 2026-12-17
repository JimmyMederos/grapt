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
    fn new(config: &grapt_platform::PublishedConfig) -> Self {
        let grant = config.credentials();
        Self {
            provider: grant.provider().clone(),
            account: grant.account().clone(),
            version: grant.version().clone(),
            expired: Vec::new(),
            histories: crate::providers::generation::RenewalHistories::default(),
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
    let mut config = grapt_platform::PublishedConfig::load_for_build(root, expected_build)
        .map_err(crate::installation::platform_refusal)?;
    let pending = chatgpt::has_pending_switch(root).map_err(|error| {
        ProductRefusal::Platform(format!("sign-in recovery refused: {:?}", error.kind()))
    })?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| ProductRefusal::Compose(error.to_string()))?;
    if pending {
        runtime
            .block_on(chatgpt::recover_pending_switch(root))
            .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
        // Explicit profiles see the recovered generation. Approved repository
        // profiles still consume their captured bytes and refuse a new account.
        config = grapt_platform::PublishedConfig::load_for_build(root, expected_build)
            .map_err(crate::installation::platform_refusal)?;
    }
    config
        .ensure_connection_store()
        .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
    if config.chatgpt_sign_ins().next().is_none() {
        return Ok(StartupRenewal::new(&config));
    }
    let client = chatgpt::production_client()
        .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
    runtime.block_on(renew(
        root,
        &config,
        expected_build,
        &client,
        chatgpt::ISSUER,
        Arc::new(SystemClock),
    ))
}

pub(crate) async fn renew(
    root: &Path,
    config: &grapt_platform::PublishedConfig,
    expected_build: Option<&str>,
    client: &chatgpt::SignInClient,
    issuer: &str,
    clock: Arc<dyn grapt_types::ClockAuthority + Send + Sync>,
) -> Result<StartupRenewal, ProductRefusal> {
    config
        .check_build(expected_build)
        .map_err(crate::installation::platform_refusal)?;
    let mut startup = StartupRenewal::new(config);
    for (grant, files) in config.chatgpt_sign_ins() {
        let history =
            startup
                .histories
                .for_grant(grant.provider(), grant.account(), grant.version());
        let mut session = open_session(root, grant, files)?.with_history(history);
        match session.prepare_startup(client, issuer, clock.clone()).await {
            Ok(Renewal::Deferred(error)) if !issuer_failure(&error) => {
                return Err(ProductRefusal::Platform(error.to_string()));
            }
            Ok(Renewal::Deferred(error)) => grapt_extensions::server_log::warn(format_args!(
                "grapt: ChatGPT renewal deferred; continuing with the current sign-in ({error})"
            )),
            Ok(_) => {}
            Err(error)
                if grant.provider() != &startup.provider
                    && matches!(&error, chatgpt::SignInError::Expired(cause) if issuer_failure(cause)) =>
            {
                startup.expired.push(ExpiredSignIn {
                    provider: grant.provider().clone(),
                    account: grant.account().clone(),
                    version: grant.version().clone(),
                    observed_at: clock.now(),
                });
                grapt_extensions::server_log::warn(left_behind(grant.provider(), &error));
            }
            Err(error) => return Err(ProductRefusal::Platform(error.to_string())),
        }
    }
    Ok(startup)
}

/// Only an additional account whose sign-in expired and could not be renewed
/// is left behind. A changed account, profile or sign-in store still refuses
/// the start for every account, as the platform does for altered credentials.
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

fn open_session(
    root: &Path,
    grant: &grapt_platform::CredentialGrant,
    files: &chatgpt::SignInFiles,
) -> Result<Session, ProductRefusal> {
    open_session_with(root, grant, files, |authority| authority)
}

pub(crate) fn open_session_with(
    root: &Path,
    grant: &grapt_platform::CredentialGrant,
    files: &chatgpt::SignInFiles,
    wrap: impl FnOnce(
        std::sync::Arc<dyn chatgpt::SignInLockAuthority>,
    ) -> std::sync::Arc<dyn chatgpt::SignInLockAuthority>,
) -> Result<Session, ProductRefusal> {
    let session = Session::open_with_files(root, grant.account().as_str(), files.clone())
        .map_err(|error| ProductRefusal::Platform(error.to_string()))?
        .ok_or_else(|| ProductRefusal::Platform(chatgpt::SignInError::Unfinished.to_string()))?;
    let authority = grant
        .sign_in_lock_authority(root)
        .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
    Ok(match authority {
        Some(authority) => session.with_lock_authority(wrap(authority)),
        None => session,
    })
}
