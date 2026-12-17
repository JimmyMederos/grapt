//! CLI adapter for the shared ChatGPT sign-in owner.
pub use grapt_login::chatgpt::*;
use grapt_types::{ClockAuthority, Timestamp};
use std::path::Path;

/// The operating system's wall clock: this module's one ambient time read.
/// It decides whether a stored token is near expiry and, when the issuer
/// states no expiry, when a fresh token lapses. It also stamps model discovery.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl ClockAuthority for SystemClock {
    #[expect(
        clippy::disallowed_methods,
        reason = "named CLI wall-clock adapter documented in clippy.toml; grapt-cli has no grapt-store dependency"
    )]
    fn now(&self) -> Timestamp {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or(0);
        Timestamp::from_millis(i64::try_from(millis).unwrap_or(i64::MAX))
    }
}

/// Every path that starts the product (`grapt code`, `launch`, `service
/// start`, embedded `run`/`attach`/`acp`) calls this first. The running service
/// continues renewal when preparing model requests. A renewal that fails
/// while the token still works is reported on stderr and the start goes on.
pub async fn renew_before_start(profile: &Path) -> Result<(), SignInError> {
    renew_before_start_with_clock(profile, &SystemClock).await
}

/// [`renew_before_start`] with an injected [`ClockAuthority`].
pub async fn renew_before_start_with_clock(
    profile: &Path,
    clock: &(dyn ClockAuthority + Sync),
) -> Result<(), SignInError> {
    // The product owns all managed sign-ins, including a migrated legacy
    // file pair. It resolves profile overrides and checks every account under
    // its generation lock before allowing an expired secondary to be skipped.
    if !requires_renewal(profile)?
        || grapt_connections::store::Store::read_snapshot(profile)
            .map_err(|error| {
                SignInError::Store(format!("cannot read connections: {:?}", error.kind()))
            })?
            .is_some()
    {
        return Ok(());
    }
    let client = production_client()?;
    match refresh_if_due(profile, &client, ISSUER, clock).await {
        Ok(Renewal::Deferred(SignInError::AccountChanged)) => Err(SignInError::AccountChanged),
        Ok(Renewal::Deferred(error)) => {
            eprintln!(
                "grapt: the ChatGPT sign-in could not be renewed yet ({error}); continuing with the current one"
            );
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    }
}

#[tokio::test]
async fn managed_profiles_leave_legacy_renewal_to_product_startup(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_connections::store::Store;
    let root = std::env::temp_dir().join(format!("grapt-managed-start-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    grapt_login::profile_security::protect_directory(&root)?;
    Store::open(&root)?.migrate(
        br#"{"provider":{
        "id":"openai","model":"gpt-5.6","account":"personal","route":"responses",
        "credential_version":"chatgpt-oauth-v1","policy_version":"policy",
        "accounts":[{"id":"work","protocol_family":"openai-responses","account":"work",
        "credential_version":"key","policy_version":"policy","route":"work",
        "credential":"work.credential","discovery":"work.json"}]}}"#,
    )?;
    std::fs::write(
        root.join("grapt.jsonc"),
        r#"{"default_model":{"providerID":"work","id":"gpt-5.6"}}"#,
    )?;
    // The legacy file pair belongs to a secondary. No issuer or CLI file
    // lock should be needed before the account-aware product owner runs.
    grapt_login::profile_security::isolate_test_keystore()?;
    save(
        &root,
        &Tokens {
            access: "expired".into(),
            refresh: "old".into(),
            expires_at: Timestamp::from_millis(1),
            account: "personal".into(),
        },
    )?;
    std::fs::create_dir(root.join("chatgpt.lock"))?;
    let result = renew_before_start(&root).await;
    std::fs::remove_dir_all(root)?;
    result?;
    Ok(())
}
