//! Keep each ChatGPT connection's model listing current. The backend filters
//! its listing by the client version a request reports, so a listing fetched
//! by an older build, or more than a day ago, is fetched again in the
//! background after start. Only a missing initial listing needs a bounded
//! fetch before platform preparation. A model selection
//! that misses meanwhile waits for it; a failed fetch keeps the cached listing,
//! and the sign-in is only read: renewal stays with the start and request paths.
use super::*;
use grapt_connections::setup::chatgpt_discovery::{
    fetch_listing, require_offered, signed_in, stale_sign_in, ChatGptDiscoveryError, RequiredModel,
};
use grapt_connections::store::Connection;
use grapt_login::chatgpt;

/// What one connection's refresh did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refreshed {
    /// The listing was fetched under this build's client version within a day.
    Current,
    /// A newly fetched listing replaced the cached one.
    Replaced,
}

#[derive(Debug, thiserror::Error)]
enum ChatGptRefreshError {
    #[error("ChatGPT discovery reader stopped")]
    ReaderStopped,
    #[error("ChatGPT discovery writer stopped")]
    WriterStopped,
    #[error("connection owner stopped")]
    OwnerStopped,
    #[error("connection publisher stopped")]
    PublisherStopped,
    #[error("{0}")]
    Discovery(#[from] ChatGptDiscoveryError),
    /// Startup never renews an optional account, so every start would refuse
    /// its repair the same way until that connection is signed in again.
    #[error("the ChatGPT sign-in for connection {0} has expired and its model listing is missing; sign in to {0} again to restore it")]
    OptionalSignInExpired(String),
    /// A background refresh never renews a sign-in, and no start renews an
    /// optional one: the connection's own next request does.
    #[error("the ChatGPT sign-in for connection {0} has expired, so its model listing was not refreshed in the background; using {0} renews it, or sign in to {0} again")]
    BackgroundSignInExpired(String),
    #[error("cannot validate the replacement model listing: {0}")]
    Configuration(#[from] grapt_platform::ConfigPublicationError),
    #[error("cannot resolve configured agent models: {0}")]
    Agents(#[from] crate::agent_definitions::AgentCatalogError),
    #[error("{0}")]
    Store(#[from] std::io::Error),
    #[error("{0}")]
    Republish(#[from] super::catalog_refresh::RepublishError),
}

/// Whether this build fetches account listings on its own. Debug and test
/// builds never do, so no test binary reaches a provider unasked.
fn fetches_on_start() -> bool {
    !cfg!(debug_assertions) && !cfg!(test)
}

impl ConnectionSetup {
    /// Whether an ordinary start may repair `failure`: a signed-in
    /// connection's listing is missing. A pinned handover never asks.
    pub(crate) fn repairs_startup_listing(failure: &grapt_platform::PlatformRefusal) -> bool {
        fetches_on_start() && missing_listing(failure).is_some()
    }

    /// Fetch the missing listing again. Only the primary connection's
    /// expired sign-in is renewed first, recorded in `histories` for the
    /// startup renewal that follows.
    pub(crate) fn repair_startup_listing(
        root: &Path,
        failure: &grapt_platform::PlatformRefusal,
        runtime: &tokio::runtime::Runtime,
        histories: &mut crate::providers::generation::RenewalHistories,
    ) -> std::io::Result<bool> {
        let Some(name) = missing_listing(failure).filter(|_| fetches_on_start()) else {
            return Ok(false);
        };
        let client = chatgpt::production_client().map_err(std::io::Error::other)?;
        repair_missing(root, name, &client, chatgpt::ISSUER, runtime, histories)
            .map_err(std::io::Error::other)
    }

    /// Begin one background refresh of stale ChatGPT listings on `runtime`;
    /// the task, when this build fetches at all.
    pub(crate) fn start_chatgpt_discovery_refresh(
        self: &Arc<Self>,
        runtime: &tokio::runtime::Handle,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if !self.activate || !fetches_on_start() {
            return None;
        }
        // Announced before the task exists, so a selection made right after
        // start waits for the models this refresh may add.
        let announced = self
            .application()
            .map(|application| application.providers.begin_refresh());
        let owner = Arc::clone(self);
        Some(runtime.spawn(async move {
            let _announced = announced;
            let client = match chatgpt::production_client() {
                Ok(client) => client,
                Err(error) => {
                    crate::diagnostics::report(format!(
                        "ChatGPT model discovery refresh skipped: {error}"
                    ));
                    return;
                }
            };
            for refused in owner.refresh_chatgpt_discovery(&client).await {
                crate::diagnostics::report(format!(
                    "ChatGPT model discovery refresh skipped: {refused}"
                ));
            }
        }))
    }

    /// Fetch every stale ChatGPT listing through `client`, then republish once
    /// if any was replaced. Returns why each refused connection kept its cache.
    pub(super) async fn refresh_chatgpt_discovery(
        &self,
        client: &chatgpt::SignInClient,
    ) -> Vec<String> {
        let root = self.root.clone();
        let connections =
            match tokio::task::spawn_blocking(move || signed_in_connections(&root)).await {
                Ok(Ok(connections)) => connections,
                Ok(Err(error)) => return vec![error.to_string()],
                Err(_) => return vec!["connection reader stopped".into()],
            };
        let mut refused = Vec::new();
        let mut replaced = false;
        for connection in &connections {
            match self.refresh_connection(client, connection).await {
                Ok(Refreshed::Replaced) => replaced = true,
                Ok(Refreshed::Current) => {}
                Err(reason) => refused.push(format!("{}: {reason}", connection.id.as_str())),
            }
        }
        if replaced {
            if let Err(reason) = self.republish_serialized().await {
                refused.push(reason.to_string());
            }
        }
        refused
    }

    async fn refresh_connection(
        &self,
        client: &chatgpt::SignInClient,
        connection: &Connection,
    ) -> Result<Refreshed, ChatGptRefreshError> {
        let now = grapt_store::SystemClock.now().as_millis();
        let (root, record) = (self.root.clone(), connection.clone());
        let tokens = match tokio::task::spawn_blocking(move || stale_sign_in(&root, &record, now))
            .await
            .map_err(|_| ChatGptRefreshError::ReaderStopped)?
        {
            Err(ChatGptDiscoveryError::SignInExpired) => {
                return Err(ChatGptRefreshError::BackgroundSignInExpired(
                    connection.id.as_str().to_owned(),
                ))
            }
            tokens => tokens?,
        };
        let Some(tokens) = tokens else {
            return Ok(Refreshed::Current);
        };
        let bytes = fetch_listing(client, connection, &tokens, now).await?;
        let permit = Arc::clone(&self.operations)
            .acquire_owned()
            .await
            .map_err(|_| ChatGptRefreshError::OwnerStopped)?;
        let (root, fetched) = (self.root.clone(), connection.clone());
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // Both the service permit and the cross-process store lock cover
            // resolving the current defaults through the atomic replacement.
            let mut store = Store::open(&root)?;
            let records = store.load()?.ok_or(ChatGptDiscoveryError::InvalidListing)?;
            let config = grapt_platform::PublishedConfig::load(&root)?;
            let agents = crate::agent_definitions::Catalog::global(&root)?;
            let required = required_models(&records, &config, &agents, &fetched);
            require_offered(&bytes, &required)?;
            config.validate_discovery(&fetched.id, &bytes)?;
            store
                .refresh_oauth_listing(&fetched, &bytes)
                .map_err(ChatGptRefreshError::Store)
        })
        .await
        .map_err(|_| ChatGptRefreshError::WriterStopped)??;
        Ok(Refreshed::Replaced)
    }

    async fn republish_serialized(&self) -> Result<(), ChatGptRefreshError> {
        let permit = Arc::clone(&self.operations)
            .acquire_owned()
            .await
            .map_err(|_| ChatGptRefreshError::OwnerStopped)?;
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            owner
                .republish()
                .map(drop)
                .map_err(ChatGptRefreshError::from)
        })
        .await
        .map_err(|_| ChatGptRefreshError::PublisherStopped)?
    }
}

fn missing_listing(failure: &grapt_platform::PlatformRefusal) -> Option<&str> {
    use grapt_platform::{ConfigPublicationError, InventoryError, PlatformRefusal};
    let PlatformRefusal::Config(ConfigPublicationError::Load(cause)) = failure else {
        return None;
    };
    match cause.downcast_ref::<InventoryError>()? {
        InventoryError::Unreadable { name, source }
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Some(name)
        }
        _ => None,
    }
}

fn repair_missing(
    root: &Path,
    name: &str,
    client: &chatgpt::SignInClient,
    issuer: &str,
    runtime: &tokio::runtime::Runtime,
    histories: &mut crate::providers::generation::RenewalHistories,
) -> Result<bool, ChatGptRefreshError> {
    use grapt_connections::store::REPAIR_LISTING;
    use grapt_platform::profile_configuration::ConnectionChange;

    let Some(records) = Store::read_snapshot(root)? else {
        return Ok(false);
    };
    let Some(fetched) = records
        .connections
        .iter()
        .find(|c| c.discovery_file == name && signed_in(c))
    else {
        return Ok(false);
    };
    // The rehearsal name must never alias a file a connection owns.
    if records.owns_file(REPAIR_LISTING)
        || records.owns_file(&grapt_connections::store::repair_listing_staged())
    {
        return Ok(false);
    }
    // Only the primary decides whether Grapt starts. An optional account is
    // never exchanged here: its rotating grant is renewed by its first
    // request, and an unreachable issuer must not hold up the start.
    let primary = records
        .profile_selection(root)?
        .is_some_and(|selected| selected.provider == fetched.id);
    ConnectionChange::check_source(root, Some(&records))?;
    let absent = || match std::fs::symlink_metadata(root.join(name)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
        Ok(_) => Ok(false),
    };
    if !absent()? {
        return Ok(false);
    }
    let now = || grapt_store::SystemClock.now().as_millis();
    let tokens = match stale_sign_in(root, fetched, now()) {
        // The listing request needs a current access token. Renew the
        // primary's here, under the connection's own sign-in owner.
        Err(ChatGptDiscoveryError::SignInExpired) if primary => {
            renew_expired(root, &records, fetched, client, issuer, runtime, histories)?;
            stale_sign_in(root, fetched, now())?
        }
        Err(ChatGptDiscoveryError::SignInExpired) => {
            return Err(ChatGptRefreshError::OptionalSignInExpired(
                fetched.id.as_str().to_owned(),
            ));
        }
        tokens => tokens?,
    };
    let Some(tokens) = tokens else {
        return Ok(false);
    };
    let bytes = runtime.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fetch_listing(client, fetched, &tokens, now()),
        )
        .await
        .map_err(|_| ChatGptDiscoveryError::TimedOut)?
    })?;

    let mut store = Store::open(root)?;
    if store.load()?.as_ref() != Some(&records) || !absent()? {
        return Ok(false);
    }
    ConnectionChange::check_source(root, Some(&records))?;
    // Rehearse the whole proposed catalog without exposing an unvalidated
    // listing at its final name. The store fences the connection at commit.
    let staged = RepairListing::write(&mut store, root, &bytes)?;
    let mut proposed = records.clone();
    proposed
        .connections
        .iter_mut()
        .find(|c| c.id == fetched.id)
        .ok_or(ChatGptDiscoveryError::InvalidListing)?
        .discovery_file = REPAIR_LISTING.to_owned();
    let config = grapt_platform::PublishedConfig::load_pending_connections(root, &proposed)?;
    // The same models a background refresh must keep: the configured and
    // stored defaults, fallback targets and agent overrides.
    let agents = crate::agent_definitions::Catalog::global(root)?;
    require_offered(
        &bytes,
        &required_models(&records, &config, &agents, fetched),
    )?;
    staged.remove()?;
    store.refresh_oauth_listing(fetched, &bytes)?;
    Ok(true)
}

/// The rehearsal copy of a fetched listing and its staging file, removed on
/// every exit. One an interrupted repair left behind is discarded first, so
/// it can never block this one.
struct RepairListing<'a>(Option<&'a Path>);

impl<'a> RepairListing<'a> {
    fn write(store: &mut Store, root: &'a Path, bytes: &[u8]) -> std::io::Result<Self> {
        store.discard_repair_listing()?;
        let staged = Self(Some(root));
        grapt_login::profile_security::replace_private_file(
            root,
            grapt_connections::store::REPAIR_LISTING,
            bytes,
        )?;
        Ok(staged)
    }

    fn remove(mut self) -> std::io::Result<()> {
        match self.0.take() {
            Some(root) => remove_repair_listing(root),
            None => Ok(()),
        }
    }
}

impl Drop for RepairListing<'_> {
    fn drop(&mut self) {
        if let Some(root) = self.0.take() {
            let _ = remove_repair_listing(root);
        }
    }
}

fn remove_repair_listing(root: &Path) -> std::io::Result<()> {
    for name in [
        grapt_connections::store::REPAIR_LISTING.to_owned(),
        grapt_connections::store::repair_listing_staged(),
    ] {
        match std::fs::remove_file(root.join(name)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            result => result?,
        }
    }
    Ok(())
}

/// Renew an expired sign-in whose listing is missing, with the ordinary
/// client and under the same store-then-slot order as the connection owner.
fn renew_expired(
    root: &Path,
    records: &grapt_connections::store::Connections,
    connection: &Connection,
    client: &chatgpt::SignInClient,
    issuer: &str,
    runtime: &tokio::runtime::Runtime,
    histories: &mut crate::providers::generation::RenewalHistories,
) -> Result<(), ChatGptRefreshError> {
    let files = sign_in_files(connection)?;
    let history = histories.for_grant(
        &connection.id,
        &connection.account,
        &connection.credential_version,
    );
    let mut session =
        chatgpt::Session::open_with_files(root, connection.account.as_str(), files.clone())
            .map_err(ChatGptDiscoveryError::from)?
            .ok_or(ChatGptDiscoveryError::SignInUnfinished)?
            .with_lock_authority(Arc::new(RepairOwner {
                records: records.clone(),
                connection: connection.id.clone(),
                files,
            }))
            .with_history(history);
    let renewal = runtime
        .block_on(session.prepare_with(
            client,
            issuer,
            Arc::new(grapt_store::SystemClock),
            chatgpt::RefreshPolicy::OnExpiry,
            |renewal| renewal,
        ))
        .map_err(ChatGptDiscoveryError::from)?;
    match renewal {
        chatgpt::Renewal::Deferred(error) => Err(ChatGptDiscoveryError::from(error).into()),
        _ => Ok(()),
    }
}

fn sign_in_files(connection: &Connection) -> Result<chatgpt::SignInFiles, ChatGptDiscoveryError> {
    let grapt_connections::store::CredentialFormat::VaultedOAuth { binding } =
        &connection.credential_format
    else {
        return Err(ChatGptDiscoveryError::SignInNotVaulted);
    };
    Ok(chatgpt::SignInFiles::new(
        connection
            .oauth_file
            .as_deref()
            .ok_or(ChatGptDiscoveryError::SignInStateAbsent)?,
        &connection.credential_file,
    )
    .and_then(|files| files.with_vault(connection.id.clone(), binding.clone()))
    .and_then(|files| files.with_generation(connection.credential_version.clone()))?)
}

/// Admit renewal only while the store still holds this exact connection.
struct RepairOwner {
    records: grapt_connections::store::Connections,
    connection: grapt_types::ProviderId,
    files: chatgpt::SignInFiles,
}

impl chatgpt::SignInLockAuthority for RepairOwner {
    fn try_own(
        &self,
        profile: &Path,
        files: &chatgpt::SignInFiles,
    ) -> std::io::Result<chatgpt::SignInFileLock> {
        use std::io::{Error, ErrorKind};
        if files != &self.files {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "foreign sign-in owner",
            ));
        }
        let store = Store::open(profile)?;
        if store.load()?.as_ref() != Some(&self.records)
            || !self
                .records
                .connections
                .iter()
                .any(|c| c.id == self.connection)
        {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "connection changed",
            ));
        }
        files.try_lock(profile)
    }
}

fn signed_in_connections(root: &Path) -> std::io::Result<Vec<Connection>> {
    Ok(Store::read_snapshot(root)?
        .into_iter()
        .flat_map(|records| records.connections)
        .filter(signed_in)
        .collect())
}

fn required_models(
    records: &grapt_connections::store::Connections,
    config: &grapt_platform::PublishedConfig,
    agents: &crate::agent_definitions::Catalog,
    connection: &Connection,
) -> Vec<RequiredModel> {
    let stored = records
        .default_model
        .as_ref()
        .filter(|stored| stored.provider == connection.id)
        .map(|stored| (stored.model.clone(), stored.variant.clone()));
    // Use the same layered definitions as child routing. The agent loader
    // admits model overrides only from trusted sources and resolves precedence.
    let overrides = agents
        .definitions
        .values()
        .filter(|agent| !agent.disabled)
        .filter_map(|agent| agent.model.as_deref());
    let effective = config.required_models(&connection.id, overrides);
    let mut required: Vec<RequiredModel> = Vec::new();
    for (model, variant) in stored.into_iter().chain(effective) {
        let model = RequiredModel {
            model: model.as_str().to_owned(),
            variant: variant.map(|variant| variant.as_str().to_owned()),
        };
        if !required.contains(&model) {
            required.push(model);
        }
    }
    required
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod startup_tests {
    use super::*;
    use grapt_connections::store::{
        next_key_files, AuthMethod, CredentialFormat, DefaultModel, Family,
    };
    use grapt_login::vault::{ApiDestination, DestinationBinding, OAuthRefreshDestination};
    use grapt_types::{
        AccountId, CredentialVersion, ModelId, ModelRouteId, PolicyVersion, ProviderId, Timestamp,
    };
    use serde_json::json;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    const LISTING: &[u8] = br#"{"models":[{"slug":"gpt-5.6","context_window":128000,"supported_reasoning_levels":[]}]}"#;

    fn profile(root: &Path, base: &str) -> TestResult<Connections> {
        profile_expiring(root, base, "work")
    }

    /// Three signed-in accounts; `expired` holds a stale access token.
    fn profile_expiring(root: &Path, base: &str, expired: &str) -> TestResult<Connections> {
        grapt_login::profile_security::isolate_test_keystore()?;
        first_use::initialize_empty_profile(root)?;
        let binding = DestinationBinding::oauth(
            ApiDestination::parse(base)?,
            OAuthRefreshDestination::parse(base)?,
        );
        let mut store = Store::open(root)?;
        let mut records = store.load()?.ok_or("records")?;
        let now = grapt_store::SystemClock.now();
        for name in ["chatgpt", "work", "reserve"] {
            let id = ProviderId::new(name).ok_or("provider")?;
            let (credential_file, discovery_file) = next_key_files(&id, None, name)?;
            records.connections.push(Connection {
                id: id.clone(),
                catalog_provider: ProviderId::new("openai").ok_or("catalog")?,
                family: Family::ChatgptCodex,
                method: AuthMethod::OauthDevice,
                label: name.into(),
                endpoint: Some(base.into()),
                watsonx_project: None,
                account: AccountId::new(name).ok_or("account")?,
                route: ModelRouteId::new(name).ok_or("route")?,
                credential_version: CredentialVersion::new(name).ok_or("version")?,
                policy_version: PolicyVersion::new("fixture-policy").ok_or("policy")?,
                oauth_file: Some(format!(
                    "{}.oauth.json",
                    credential_file.trim_end_matches(".credential")
                )),
                credential_file,
                discovery_file,
                credential_format: CredentialFormat::VaultedOAuth {
                    binding: binding.clone(),
                },
            });
            records.default_model.get_or_insert(DefaultModel {
                provider: id.clone(),
                model: ModelId::new("gpt-5.6").ok_or("model")?,
                variant: None,
            });
            let tokens = chatgpt::Tokens {
                access: format!("fixture-{name}"),
                refresh: "fixture-refresh".into(),
                expires_at: Timestamp::from_millis(if name == expired { 1 } else { i64::MAX }),
                account: name.into(),
            };
            store.install_oauth_with(
                &records,
                &id,
                VaultSecret::oauth(tokens)?,
                &binding,
                base,
                LISTING,
                now,
                || Ok(()),
            )?;
            // Dated once published, as an in-app sign-in is.
            store.record_sign_in(&id, grapt_store::SystemClock.now())?;
        }
        let path = root.join("grapt.jsonc");
        let mut config: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        config["fallback_chain"] = json!([
            {"provider":"work","model":"gpt-5.6"}, {"provider":"reserve","model":"gpt-5.6"}
        ]);
        std::fs::write(path, serde_json::to_vec(&config)?)?;
        Ok(records)
    }

    async fn answer(listener: &tokio::net::TcpListener, body: &[u8]) -> TestResult {
        respond(listener, "200 OK", body).await
    }

    async fn respond(listener: &tokio::net::TcpListener, status: &str, body: &[u8]) -> TestResult {
        let (mut socket, _) = listener.accept().await?;
        let mut buf = [0; 4096];
        assert_ne!(socket.read(&mut buf).await?, 0);
        socket
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .await?;
        socket.write_all(body).await?;
        Ok(())
    }

    /// A token endpoint answer that rotates the refresh token.
    fn renewed(account: &str) -> String {
        use base64::Engine;
        let encoded = |value: serde_json::Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
        };
        let expiry = grapt_store::SystemClock.now().as_millis() / 1000 + 3_600;
        let token = format!(
            "{}.{}.sig",
            encoded(json!({"alg":"none"})),
            encoded(json!({"exp":expiry,"chatgpt_account_id":account}))
        );
        json!({"access_token":token,"refresh_token":"rotated-refresh"}).to_string()
    }

    fn stored(root: &Path, connection: &Connection) -> TestResult<chatgpt::Tokens> {
        Ok(sign_in_files(connection)?
            .load(root)?
            .ok_or("stored sign-in")?)
    }

    async fn nothing_arrives(listener: &tokio::net::TcpListener) -> bool {
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err()
    }

    /// The live owner a fallback hop opens for `work`, renewing at `base`,
    /// and the availability flag it shares with the catalog.
    fn hop_owner(
        root: &Path,
        base: &str,
    ) -> TestResult<(
        Arc<dyn grapt_provider::CredentialOwner>,
        Arc<std::sync::atomic::AtomicBool>,
    )> {
        let mut parts = grapt_platform::PlatformOwner::prepare(root)?.into_provider_parts()?;
        let secondary = parts.take_secondary_credentials();
        let work = ProviderId::new("work").ok_or("work")?;
        let flag = secondary.availability().remove(&work).ok_or("work flag")?;
        let (_store, targets, _, _, _) = parts.into_components();
        let (provider, credential) = secondary
            .into_parts()
            .0
            .into_iter()
            .find(|(provider, _)| provider == &work)
            .ok_or("work custody")?;
        let target =
            targets.issue_selected(&provider, &ModelId::new("gpt-5.6").ok_or("model")?, None)?;
        let request = grapt_platform::CredentialResolutionRequest::new(
            &target,
            credential.record().clone(),
            grapt_provider::ProtocolFamily::ChatGptCodex,
            credential.placement(),
        );
        let (_, source) = credential.into_refreshable(request)?;
        let owner = crate::execution::open_with_issuer(
            source,
            chatgpt::RenewalHistory::default(),
            chatgpt::loopback_client(base)?,
            base,
        )?;
        Ok((owner, flag))
    }

    #[tokio::test]
    async fn an_optional_account_starts_without_its_issuer_and_keeps_its_rotating_grant(
    ) -> TestResult {
        let _batch = grapt_login::profile_security::ProtectionBatch::begin()?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("profile");
        // The issuer accepts connections but never answers one.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let records = profile(&root, &base)?;
        let config = grapt_platform::PublishedConfig::load(&root)?;
        let client = chatgpt::loopback_client(&base)?;
        let renew = || {
            crate::compose::renewal::renew(
                &root,
                &config,
                None,
                &client,
                &base,
                Arc::new(grapt_store::SystemClock),
            )
        };
        let (_, work) = config
            .chatgpt_sign_ins()
            .find(|(grant, _)| grant.provider().as_str() == "work")
            .ok_or("work")?;
        let lock = work.try_lock(&root)?;
        tokio::time::timeout(Duration::from_secs(5), renew()).await??;
        drop(lock);
        let startup = tokio::time::timeout(Duration::from_secs(5), renew()).await??;
        assert!(
            nothing_arrives(&listener).await,
            "startup contacted the issuer"
        );
        let kept = stored(&root, &records.connections[1])?;
        assert_eq!(
            (kept.access.as_str(), kept.refresh.as_str()),
            ("fixture-work", "fixture-refresh")
        );
        let app = open_app(&root, startup)?;
        let snapshot = app.providers.snapshot();
        let live = snapshot.live.as_ref().ok_or("live providers")?;
        assert!(live.openers.contains_key(&records.connections[1].id));
        let chain: Vec<_> = live
            .fallback_chain()
            .targets()
            .iter()
            .map(|target| target.provider.as_str().to_owned())
            .collect();
        assert_eq!(chain, ["work", "reserve"]);
        let state = root.join(records.connections[1].oauth_file.as_ref().ok_or("state")?);
        std::fs::remove_file(&state)?;
        renew().await?;
        let inputs = grapt_platform::PreparedProviderInputs::prepare(&root)?.into_components()?;
        assert_eq!(inputs.secondary_credentials.into_parts().1.len(), 1);
        grapt_login::profile_security::replace_private_file(
            &root,
            state.file_name().and_then(|n| n.to_str()).ok_or("name")?,
            b"damaged",
        )?;
        assert!(renew().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_stale_fallback_account_renews_when_a_hop_opens_it() -> TestResult {
        let _batch = grapt_login::profile_security::ProtectionBatch::begin()?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("profile");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let records = profile(&root, &base)?;
        let (owner, unavailable) = hop_owner(&root, &base)?;
        assert!(unavailable.load(std::sync::atomic::Ordering::Relaxed));
        let reply = renewed("work");
        let (served, current) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(answer(&listener, reply.as_bytes()), owner.current())
        })
        .await?;
        served?;
        current?;
        assert!(!unavailable.load(std::sync::atomic::Ordering::Relaxed));
        let rotated = stored(&root, &records.connections[1])?;
        assert_eq!(rotated.refresh, "rotated-refresh");
        assert_ne!(rotated.access, "fixture-work");
        Ok(())
    }

    /// A hop target that cannot renew fails credential preparation, which the
    /// provider marks as unsent and routing skips for the next target.
    #[tokio::test]
    async fn a_fallback_account_whose_renewal_fails_is_never_sent() -> TestResult {
        let _batch = grapt_login::profile_security::ProtectionBatch::begin()?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("unreachable");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        profile(&root, &base)?;
        let (owner, unavailable) = hop_owner(&root, &base)?;
        drop(listener);
        assert!(
            tokio::time::timeout(Duration::from_secs(8), owner.current())
                .await?
                .is_err()
        );
        assert!(unavailable.load(std::sync::atomic::Ordering::Relaxed));

        let root = dir.path().join("refused");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let records = profile(&root, &base)?;
        let (owner, _) = hop_owner(&root, &base)?;
        let (served, current) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(
                respond(
                    &listener,
                    "400 Bad Request",
                    br#"{"error":"invalid_grant"}"#
                ),
                owner.current()
            )
        })
        .await?;
        served?;
        assert!(current.is_err());
        // The recorded refusal answers later hops without the issuer.
        assert!(owner.current().await.is_err());
        assert!(nothing_arrives(&listener).await);
        let kept = stored(&root, &records.connections[1])?;
        assert_eq!(kept.refresh, "fixture-refresh");
        Ok(())
    }

    fn limits() -> TestResult<crate::providers::limits::ProductionProviderLimits> {
        let capacity = std::num::NonZeroUsize::new(1).ok_or("capacity")?;
        Ok(crate::providers::limits::ProductionProviderLimits {
            connect: Duration::from_secs(1),
            response_head: Duration::from_secs(1),
            active_attempts: capacity,
            child_attempts: capacity,
        })
    }

    fn open_app(
        root: &Path,
        startup: crate::compose::renewal::StartupRenewal,
    ) -> TestResult<Arc<ServerApplication>> {
        let mut parts = grapt_platform::PlatformOwner::prepare(root)?.into_provider_parts()?;
        let secondary = startup.apply(&mut parts)?;
        let (mut store, targets, _, credential, _) = parts.into_components();
        crate::commit_executor::install(&mut store);
        let (app, _driver, _plugins) = crate::assembly::open_production_application(
            root,
            store,
            crate::assembly::ProviderWiring {
                targets,
                credential,
                secondary_credentials: secondary,
                histories: startup.into_histories(),
                endpoint: crate::providers::endpoint::provider_endpoint()?,
                limits: limits()?,
            },
            crate::application::event_hub()?,
            false,
        )?;
        Ok(app)
    }

    /// The primary's listing with `gpt-6.2-sol` added, stored, and the
    /// application started on it; and that listing.
    async fn offering_app(
        root: &Path,
        base: &str,
        primary: &Connection,
    ) -> TestResult<(Arc<ServerApplication>, Vec<u8>)> {
        let mut offering: serde_json::Value = serde_json::from_slice(LISTING)?;
        offering["models"]
            .as_array_mut()
            .ok_or("models")?
            .push(json!({
                "slug":"gpt-6.2-sol","context_window":128000,"supported_reasoning_levels":[]
            }));
        let offering = serde_json::to_vec(&offering)?;
        Store::open(root)?.refresh_oauth_listing(primary, &offering)?;
        let client = chatgpt::loopback_client(base)?;
        let config = grapt_platform::PublishedConfig::load(root)?;
        let startup = crate::compose::renewal::renew(
            root,
            &config,
            None,
            &client,
            base,
            Arc::new(grapt_store::SystemClock),
        )
        .await?;
        Ok((open_app(root, startup)?, offering))
    }

    /// Publish a generation over `records`, as a reconnect or refresh does.
    fn republish(app: &ServerApplication, root: &Path, records: &Connections) -> TestResult {
        app.providers.publish(app.prepare_provider_generation(
            grapt_platform::PreparedProviderInputs::prepare_pending_connections(root, records)?,
            &crate::providers::endpoint::provider_endpoint()?,
            limits()?,
        )?);
        Ok(())
    }

    /// A new Session that saved `model`, created in a later millisecond than
    /// any sign-in before it.
    fn saved_session(
        app: &ServerApplication,
        root: &Path,
        model: &serde_json::Value,
    ) -> TestResult<grapt_types::SessionId> {
        let saved = crate::application::selection::resolve_model(app, model)?;
        new_session(app, root, Some(saved))
    }

    /// A new Session with nothing in its history, after any earlier sign-in's
    /// millisecond, saving `model` when given.
    fn new_session(
        app: &ServerApplication,
        root: &Path,
        model: Option<serde_json::Value>,
    ) -> TestResult<grapt_types::SessionId> {
        std::thread::sleep(Duration::from_millis(3));
        let seed = grapt_session::SessionSeed::new(
            app.catalog_snapshot().project.clone(),
            root.to_str().ok_or("path")?.to_owned(),
            "saved",
        )?;
        let seed = match model {
            Some(model) => seed.with_model(model)?,
            None => seed,
        };
        Ok(app.create_session_record(&seed)?)
    }

    /// When `session`'s history began, read as a prompt reads it.
    fn history_began(app: &ServerApplication, session: &grapt_types::SessionId) -> Option<i64> {
        let session = session.clone();
        app.control_gateway()
            .exclusive_blocking(move |inbox| {
                crate::application::selection::history_began(inbox.store(), &session)
            })
            .ok()
            .flatten()
    }

    #[tokio::test]
    async fn saved_and_pinned_models_removed_by_refresh_use_the_same_accounts_default() -> TestResult
    {
        let _batch = grapt_login::profile_security::ProtectionBatch::begin()?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("profile");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let records = profile(&root, &base)?;
        let primary = &records.connections[0];
        let (app, _) = offering_app(&root, &base, primary).await?;
        let retired = json!({"providerID":"chatgpt","id":"gpt-6.2-sol"});
        let session = saved_session(&app, &root, &retired)?;
        Store::open(&root)?.refresh_oauth_listing(primary, LISTING)?;
        republish(&app, &root, &records)?;
        let record = crate::application::context::session_record(&app, &session)
            .map_err(|error| format!("{error:?}"))?;
        assert_eq!(record.model.as_ref(), Some(&retired));
        // The Session's whole history began under this sign-in, so its saved
        // model recovers on that same account's default.
        let replacement = json!({"providerID":"chatgpt","id":"gpt-5.6"});
        let snapshot = app.providers.snapshot();
        let live = snapshot.live.as_ref().ok_or("live providers")?;
        let began = || history_began(&app, &session);
        assert!(began().is_some());
        assert_eq!(
            live.session_selection(record.model.as_ref(), None, &began),
            replacement
        );
        assert!(crate::application::selection::resolve_model(&app, &retired).is_err());
        // An agent-pinned model carries the Session's conversation as a saved
        // one does: it recovers once that history is dated after the sign-in,
        // and never while it cannot be dated.
        let unknown = || None;
        assert_eq!(
            live.session_selection(None, Some(&retired), &began),
            replacement
        );
        assert_eq!(
            live.session_selection(None, Some(&retired), &unknown),
            retired
        );
        let saved = json!({"providerID":"reserve","id":"gpt-5.6"});
        assert_eq!(
            live.session_selection(Some(&saved), Some(&retired), &began),
            saved
        );
        // A saved model whose Session history cannot be dated never moves.
        assert_eq!(
            live.session_selection(Some(&retired), None, &unknown),
            retired
        );
        // A subagent's definition or parent model recovers too, forking this
        // Session's history or not. Explicit selections stay strict.
        for forks in [false, true] {
            for (definition, parent) in [(Some(&retired), None), (None, Some(&retired))] {
                let routing =
                    crate::subagent::child_routing(&app, &session, parent, definition, forks)
                        .map_err(|error| error.to_string())?;
                assert_eq!(routing.selection.as_ref(), Some(&replacement));
                let child = routing.target.ok_or("child target")?;
                assert_eq!(
                    (child.provider().as_str(), child.model().as_str()),
                    ("chatgpt", "gpt-5.6")
                );
            }
        }

        // The same connection signed in again to another account starts a
        // fresh listing that retires nothing, so the model is refused rather
        // than moved onto the replacement account.
        std::thread::sleep(Duration::from_millis(5));
        let reconnected = reconnect(&root, &base, &primary.id, "other-account", LISTING)?;
        republish(&app, &root, &reconnected)?;
        let snapshot = app.providers.snapshot();
        let live = snapshot.live.as_ref().ok_or("live providers")?;
        assert_eq!(
            live.session_selection(Some(&retired), None, &began),
            retired
        );
        assert!(app.executor.session_target(record.model.as_ref()).is_err());
        for forks in [false, true] {
            let routing =
                crate::subagent::child_routing(&app, &session, Some(&retired), None, forks);
            assert!(routing.is_err());
        }
        Ok(())
    }

    /// Account A saves a model. The connection is signed in to account B,
    /// whose first listing also offers it, and B's own refresh then retires
    /// it. A's conversation never moves onto B's default; a Session that
    /// began under B's sign-in does.
    #[tokio::test]
    async fn a_model_another_account_retired_never_moves_an_earlier_accounts_session() -> TestResult
    {
        let _batch = grapt_login::profile_security::ProtectionBatch::begin()?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("profile");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let records = profile(&root, &base)?;
        let primary = &records.connections[0];
        let (app, offering) = offering_app(&root, &base, primary).await?;
        let model = json!({"providerID":"chatgpt","id":"gpt-6.2-sol"});
        let earlier = saved_session(&app, &root, &model)?;
        std::thread::sleep(Duration::from_millis(5));

        // Account B's first listing offers the model too.
        let reconnected = reconnect(&root, &base, &primary.id, "account-b", &offering)?;
        republish(&app, &root, &reconnected)?;
        let later = saved_session(&app, &root, &model)?;
        let account_b = reconnected
            .connections
            .iter()
            .find(|record| record.id == primary.id)
            .ok_or("reconnected connection")?;
        Store::open(&root)?.refresh_oauth_listing(account_b, LISTING)?;
        republish(&app, &root, &reconnected)?;

        let snapshot = app.providers.snapshot();
        let live = snapshot.live.as_ref().ok_or("live providers")?;
        let inventory = live.targets.0.inventory().ok_or("inventory")?;
        let retired = grapt_types::ModelId::new("gpt-6.2-sol").ok_or("model")?;
        assert!(inventory.retired_by_refresh(&primary.id, &retired));
        let replacement = json!({"providerID":"chatgpt","id":"gpt-5.6"});
        let earlier_began = || history_began(&app, &earlier);
        assert!(earlier_began().is_some());
        assert_eq!(
            live.session_selection(Some(&model), None, &earlier_began),
            model,
            "account A's Session moved onto account B"
        );
        // Account A's Session running an agent that pins the model keeps
        // it too: a pinned model carries that same conversation.
        assert_eq!(
            live.session_selection(None, Some(&model), &earlier_began),
            model,
            "account A's pinned Session moved onto account B"
        );
        // A child of A's Session that inherits its model, or forks its
        // history under a definition pinning the model, is refused before
        // any child exists, so no replacement is ever persisted on one.
        for forks in [false, true] {
            assert!(
                crate::subagent::child_routing(&app, &earlier, Some(&model), None, forks).is_err()
            );
        }
        assert!(crate::subagent::child_routing(&app, &earlier, None, Some(&model), true).is_err());
        // A child that starts with no conversation carries none of A's: its
        // definition model recovers on B's default.
        let fresh = crate::subagent::child_routing(&app, &earlier, None, Some(&model), false)
            .map_err(|error| error.to_string())?;
        assert_eq!(fresh.selection.as_ref(), Some(&replacement));

        let later_began = || history_began(&app, &later);
        assert_eq!(
            live.session_selection(Some(&model), None, &later_began),
            replacement
        );
        for (definition, parent, forks) in [
            (None, Some(&model), false),
            (None, Some(&model), true),
            (Some(&model), None, true),
        ] {
            let routing = crate::subagent::child_routing(&app, &later, parent, definition, forks)
                .map_err(|error| error.to_string())?;
            assert_eq!(routing.selection.as_ref(), Some(&replacement));
            assert!(routing.recovered_sign_in.is_some());
            assert!(crate::subagent::verify_recovered_sign_in(
                &app,
                routing.recovered_sign_in.as_ref()
            ));
            let mut rotated = routing.recovered_sign_in.clone().ok_or("stamp")?;
            rotated.1.account = grapt_types::AccountId::new("account-other").ok_or("account")?;
            assert!(!crate::subagent::verify_recovered_sign_in(
                &app,
                Some(&rotated)
            ));
            let guard = crate::providers::generation::RecoveredSessionGuard {
                provider: rotated.0.clone(),
                stamp: rotated.1.clone(),
                selection: replacement.clone(),
            };
            assert!(app
                .providers
                .bind_recovered_session(later.clone(), guard.clone()));
            assert_eq!(app.providers.recovered_session(&later), Ok(Some(guard)));
        }
        // A new, empty Session under B recovers an agent-pinned model.
        let empty = new_session(&app, &root, None)?;
        let empty_began = || history_began(&app, &empty);
        assert_eq!(
            live.session_selection(None, Some(&model), &empty_began),
            replacement
        );
        Ok(())
    }

    /// The sign-in boundary is the store's own record, read after
    /// publication. A conversation dated before it or in its very millisecond
    /// never moves; only one strictly after it does, and an undated one never.
    #[tokio::test]
    async fn only_history_strictly_after_the_recorded_sign_in_recovers() -> TestResult {
        let _batch = grapt_login::profile_security::ProtectionBatch::begin()?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("profile");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let records = profile(&root, &base)?;
        let primary = &records.connections[0];
        let (app, _) = offering_app(&root, &base, primary).await?;
        Store::open(&root)?.refresh_oauth_listing(primary, LISTING)?;
        republish(&app, &root, &records)?;
        let recorded = grapt_connections::store::SignIns::read(&root)
            .current(&primary.id, &primary.account, &primary.credential_version)
            .ok_or("recorded sign-in")?;
        let at = recorded.signed_in_at_ms;
        assert!(recorded.retired.contains("gpt-6.2-sol"));
        let snapshot = app.providers.snapshot();
        let live = snapshot.live.as_ref().ok_or("live providers")?;
        let inventory = live.targets.0.inventory().ok_or("inventory")?;
        assert_eq!(
            inventory
                .sign_in_stamp(&primary.id)
                .map(|stamp| stamp.signed_in_at_ms),
            Some(at)
        );

        use crate::providers::generation::began_after_sign_in;
        let model = json!({"providerID":"chatgpt","id":"gpt-6.2-sol"});
        let replacement = json!({"providerID":"chatgpt","id":"gpt-5.6"});
        for (began, moves) in [
            (Some(at - 1), false),
            (Some(at), false),
            (None, false),
            (Some(at + 1), true),
        ] {
            assert_eq!(began_after_sign_in(began, Some(at)), moves, "{began:?}");
            let read = || began;
            let expected = if moves { &replacement } else { &model };
            assert_eq!(&live.session_selection(Some(&model), None, &read), expected);
            assert_eq!(&live.session_selection(None, Some(&model), &read), expected);
        }
        assert!(!began_after_sign_in(Some(at + 1), None));
        Ok(())
    }

    /// A background refresh never renews a sign-in. An optional account
    /// whose sign-in expired keeps its listing, is named, and is never
    /// promised a renewal at the next start, which never renews it.
    #[tokio::test]
    async fn a_background_refresh_never_promises_an_optional_renewal_at_the_next_start(
    ) -> TestResult {
        let _batch = grapt_login::profile_security::ProtectionBatch::begin()?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("profile");
        // Nothing listens: the current accounts' fetches fail at once.
        let base = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            format!("http://{}", listener.local_addr()?)
        };
        let records = profile_expiring(&root, &base, "work")?;
        let work = &records.connections[1];
        assert_ne!(
            records.default_model.as_ref().map(|model| &model.provider),
            Some(&work.id)
        );
        let kept = std::fs::read(root.join(&work.discovery_file))?;
        let (owner, _driver) = ConnectionSetup::administration(
            &root,
            crate::application::event_hub()?,
            limits()?,
            false,
        );
        let refused = owner
            .refresh_chatgpt_discovery(&chatgpt::loopback_client(&base)?)
            .await;
        let line = refused
            .iter()
            .find(|line| line.starts_with("work: "))
            .ok_or("the expired account was not reported")?;
        assert!(line.contains("expired"), "{line}");
        assert!(line.contains("sign in to work again"), "{line}");
        assert!(!line.contains("next start"), "{line}");
        assert_eq!(std::fs::read(root.join(&work.discovery_file))?, kept);
        let tokens = stored(&root, work)?;
        assert_eq!(tokens.refresh, "fixture-refresh");
        Ok(())
    }

    /// Sign `provider` in again to `account`, writing its first `listing`.
    fn reconnect(
        root: &Path,
        base: &str,
        provider: &ProviderId,
        account: &str,
        listing: &[u8],
    ) -> TestResult<Connections> {
        let binding = DestinationBinding::oauth(
            ApiDestination::parse(base)?,
            OAuthRefreshDestination::parse(base)?,
        );
        let mut store = Store::open(root)?;
        let mut records = store.load()?.ok_or("records")?;
        let record = records
            .connections
            .iter_mut()
            .find(|record| &record.id == provider)
            .ok_or("connection")?;
        let (credential_file, discovery_file) =
            next_key_files(provider, Some(&*record), "reconnect")?;
        record.account = AccountId::new(account).ok_or("account")?;
        record.credential_version = CredentialVersion::new(account).ok_or("version")?;
        record.oauth_file = Some(format!(
            "{}.oauth.json",
            credential_file.trim_end_matches(".credential")
        ));
        record.credential_file = credential_file;
        record.discovery_file = discovery_file;
        let tokens = chatgpt::Tokens {
            access: format!("fixture-{account}"),
            refresh: "fixture-refresh".into(),
            expires_at: Timestamp::from_millis(i64::MAX),
            account: account.into(),
        };
        store.install_oauth_with(
            &records,
            provider,
            VaultSecret::oauth(tokens)?,
            &binding,
            base,
            listing,
            grapt_store::SystemClock.now(),
            || Ok(()),
        )?;
        store.record_sign_in(provider, grapt_store::SystemClock.now())?;
        Ok(records)
    }

    /// An optional account's expired grant is never exchanged to repair its
    /// listing: no issuer is contacted, the rotating refresh token is kept,
    /// and the answer comes at once instead of after an issuer timeout.
    #[test]
    fn an_expired_optional_account_is_never_renewed_to_repair_its_listing() -> TestResult {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        // The issuer takes connections into its backlog and never answers.
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let base = format!("http://{}", listener.local_addr()?);
        let _batch = grapt_login::profile_security::ProtectionBatch::begin()?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("profile");
        let records = profile_expiring(&root, &base, "work")?;
        let work = &records.connections[1];
        std::fs::remove_file(root.join(&work.discovery_file))?;
        let failure = grapt_platform::PublishedConfig::load_for_build(&root, None)
            .err()
            .ok_or("missing listing")?;
        let name = missing_listing(&failure).ok_or("missing listing name")?;
        assert_eq!(name, work.discovery_file);
        let started = tokio::time::Instant::now();
        let refused = repair_missing(
            &root,
            name,
            &chatgpt::loopback_client(&base)?,
            &base,
            &runtime,
            &mut Default::default(),
        )
        .err()
        .ok_or("an expired optional account was renewed")?;
        assert!(started.elapsed() < Duration::from_secs(2));
        // No start renews it, so the answer names the connection to sign in
        // again and never promises a renewal at the next start.
        assert!(
            matches!(&refused, ChatGptRefreshError::OptionalSignInExpired(id) if id == work.id.as_str()),
            "{refused}"
        );
        let message = refused.to_string();
        assert!(message.contains(&format!("sign in to {} again", work.id.as_str())));
        assert!(!message.contains("next start"), "{message}");
        assert!(runtime.block_on(nothing_arrives(&listener)));
        let kept = stored(&root, work)?;
        assert_eq!(
            (kept.access.as_str(), kept.refresh.as_str()),
            ("fixture-work", "fixture-refresh")
        );
        Ok(())
    }

    /// Answer every request: token exchanges with a rotated one-hour grant,
    /// counted, and anything else with the listing.
    async fn issuer_and_backend(
        listener: tokio::net::TcpListener,
        renewals: Arc<std::sync::atomic::AtomicUsize>,
    ) -> std::io::Result<()> {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut buf = [0; 4096];
            let read = socket.read(&mut buf).await?;
            let head = String::from_utf8_lossy(&buf[..read]);
            let body = if head
                .lines()
                .next()
                .is_some_and(|line| line.contains("/oauth/token"))
            {
                renewals.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                renewed("chatgpt").into_bytes()
            } else {
                LISTING.to_vec()
            };
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await?;
            socket.write_all(&body).await?;
        }
    }

    /// The one-hour grant a listing repair just renewed lies inside the
    /// startup margin. Startup continues the repair's history, so the issuer
    /// sees one exchange, not two.
    #[test]
    fn a_grant_renewed_by_listing_repair_is_not_exchanged_again_at_start() -> TestResult {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let base = format!("http://{}", listener.local_addr()?);
        let _batch = grapt_login::profile_security::ProtectionBatch::begin()?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("profile");
        let records = profile_expiring(&root, &base, "chatgpt")?;
        std::fs::remove_file(root.join(&records.connections[0].discovery_file))?;
        let failure = grapt_platform::PublishedConfig::load_for_build(&root, None)
            .err()
            .ok_or("missing listing")?;
        let name = missing_listing(&failure).ok_or("missing listing name")?;
        let renewals = Arc::new(AtomicUsize::new(0));
        let server = runtime.spawn(issuer_and_backend(listener, Arc::clone(&renewals)));
        let client = chatgpt::loopback_client(&base)?;
        let mut histories = crate::providers::generation::RenewalHistories::default();
        assert!(repair_missing(
            &root,
            name,
            &client,
            &base,
            &runtime,
            &mut histories
        )?);
        assert_eq!(renewals.load(Ordering::SeqCst), 1);
        let config = grapt_platform::PublishedConfig::load(&root)?;
        let start = |histories| {
            runtime.block_on(crate::compose::renewal::renew_with(
                &root,
                &config,
                None,
                &client,
                &base,
                Arc::new(grapt_store::SystemClock),
                histories,
            ))
        };
        start(histories)?;
        assert_eq!(renewals.load(Ordering::SeqCst), 1);
        // Without that history the same start exchanges it again.
        start(Default::default())?;
        assert_eq!(renewals.load(Ordering::SeqCst), 2);
        server.abort();
        Ok(())
    }

    #[test]
    fn missing_listing_is_repaired_before_loading_but_damage_is_not_absence() -> TestResult {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let base = format!("http://{}", listener.local_addr()?);
        let _batch = grapt_login::profile_security::ProtectionBatch::begin()?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("profile");
        let records = profile(&root, &base)?;
        let path = root.join(&records.connections[0].discovery_file);
        std::fs::remove_file(&path)?;
        let failure = grapt_platform::PublishedConfig::load_for_build(&root, None)
            .err()
            .ok_or("missing listing")?;
        let served = runtime.spawn(async move { answer(&listener, LISTING).await.is_ok() });
        assert!(repair_missing(
            &root,
            missing_listing(&failure).ok_or("missing listing name")?,
            &chatgpt::loopback_client(&base)?,
            &base,
            &runtime,
            &mut Default::default(),
        )?);
        assert!(runtime.block_on(served)?);
        grapt_platform::PublishedConfig::load(&root)?;
        std::fs::write(path, b"invalid")?;
        let failure = grapt_platform::PublishedConfig::load_for_build(&root, None)
            .err()
            .ok_or("damaged listing")?;
        assert!(missing_listing(&failure).is_none());
        Ok(())
    }

    #[test]
    fn repair_renews_an_expired_sign_in_and_keeps_required_models() -> TestResult {
        use grapt_connections::store::{repair_listing_staged, REPAIR_LISTING};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let base = format!("http://{}", listener.local_addr()?);
        let _batch = grapt_login::profile_security::ProtectionBatch::begin()?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("profile");
        let records = profile_expiring(&root, &base, "chatgpt")?;
        let path = root.join("grapt.jsonc");
        let mut config: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        config["agents"] = json!({"helper":{"model":"chatgpt/gpt-6.2-sol"}});
        std::fs::write(&path, serde_json::to_vec(&config)?)?;
        let primary = &records.connections[0];
        let listing = root.join(&primary.discovery_file);
        std::fs::remove_file(&listing)?;
        let failure = grapt_platform::PublishedConfig::load_for_build(&root, None)
            .err()
            .ok_or("missing listing")?;
        let name = missing_listing(&failure).ok_or("missing listing name")?;
        let client = chatgpt::loopback_client(&base)?;
        let mut histories = crate::providers::generation::RenewalHistories::default();
        let listener = Arc::new(listener);
        let serve = |replies: Vec<(&'static str, Vec<u8>)>| {
            let listener = Arc::clone(&listener);
            runtime.spawn(async move {
                for (status, body) in replies {
                    respond(&listener, status, &body)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok::<_, String>(())
            })
        };
        // The expired primary renews first; the listing then lacks the
        // agent's pinned model, so nothing is installed or left behind.
        let served = serve(vec![
            ("200 OK", renewed("chatgpt").into_bytes()),
            ("200 OK", LISTING.to_vec()),
        ]);
        let refused = repair_missing(&root, name, &client, &base, &runtime, &mut histories)
            .err()
            .ok_or("a listing without a required model was installed")?;
        assert!(refused.to_string().contains("gpt-6.2-sol"), "{refused}");
        runtime.block_on(served)??;
        assert_eq!(stored(&root, primary)?.refresh, "rotated-refresh");
        assert!(!listing.exists());
        assert!(!root.join(REPAIR_LISTING).exists());
        assert!(!root.join(repair_listing_staged()).exists());

        // An interrupted repair left its rehearsal and its staging file. The
        // writer stages exclusively, so neither may block this repair.
        grapt_login::profile_security::replace_private_file(&root, REPAIR_LISTING, LISTING)?;
        grapt_login::profile_security::replace_private_file(&root, "interrupted.json", LISTING)?;
        std::fs::rename(
            root.join("interrupted.json"),
            root.join(repair_listing_staged()),
        )?;
        let mut offered: serde_json::Value = serde_json::from_slice(LISTING)?;
        offered["models"].as_array_mut().ok_or("models")?.push(
            json!({"slug":"gpt-6.2-sol","context_window":128000,"supported_reasoning_levels":[]}),
        );
        let served = serve(vec![("200 OK", serde_json::to_vec(&offered)?)]);
        assert!(repair_missing(
            &root,
            name,
            &client,
            &base,
            &runtime,
            &mut histories
        )?);
        runtime.block_on(served)??;
        assert!(!root.join(REPAIR_LISTING).exists());
        assert!(!root.join(repair_listing_staged()).exists());
        grapt_platform::PublishedConfig::load(&root)?;

        // A rehearsal copy left by a crash outlives opening the store; the
        // next repair discards it under the store lock.
        grapt_login::profile_security::replace_private_file(&root, REPAIR_LISTING, LISTING)?;
        let mut store = Store::open(&root)?;
        assert!(root.join(REPAIR_LISTING).exists());
        store.discard_repair_listing()?;
        assert!(!root.join(REPAIR_LISTING).exists());
        Ok(())
    }
}
