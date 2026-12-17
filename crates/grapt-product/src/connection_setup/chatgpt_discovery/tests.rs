use super::*;
use grapt_connections::store::{next_key_files, DefaultModel};
use grapt_connections::store::{AuthMethod, CredentialFormat, Family};
use grapt_login::vault::{
    ApiDestination, DestinationBinding, OAuthRefreshDestination, VaultSecret,
};
use grapt_types::{
    AccountId, CredentialVersion, ModelId, ModelRouteId, PolicyVersion, ProviderId, Timestamp,
};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A listing an older build stored: no client version, fetched long ago.
const STORED: &str =
    r#"{"models":[{"slug":"gpt-5.6","context_window":272000,"supported_reasoning_levels":[]}]}"#;
const LIVE: &str = r#"{"models":[{"slug":"gpt-5.6","context_window":272000,"supported_reasoning_levels":[]},{"slug":"gpt-6.2-sol","visibility":"list","minimal_client_version":"0.174.0","context_window":272000,"supported_reasoning_levels":[]}]}"#;

struct Profile(
    PathBuf,
    tokio::sync::oneshot::Receiver<crate::prompt_driver::PromptDriver>,
);
impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Answer each request in turn with the next of `replies`, sending each
/// request head to the returned receiver.
async fn backend(
    replies: Vec<String>,
) -> std::io::Result<(String, tokio::sync::mpsc::Receiver<String>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let (seen, heads) = tokio::sync::mpsc::channel(4);
    tokio::spawn(async move {
        for reply in replies {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut head = Vec::new();
            let mut chunk = [0; 1024];
            while !head.ends_with(b"\r\n\r\n") {
                match socket.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => head.extend_from_slice(&chunk[..count]),
                }
            }
            let _ = seen.send(String::from_utf8_lossy(&head).into_owned()).await;
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    Ok((base, heads))
}

fn reply(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

const DAY: i64 = 24 * 60 * 60 * 1000;

/// A profile signed in to ChatGPT at `backend` with a sign-in that expires in
/// `expires_in` milliseconds, holding `STORED` as its listing. Its owner
/// activates providers when `activate`, as a running service's does.
fn signed_in_profile(
    name: &str,
    backend: &str,
    expires_in: i64,
    activate: bool,
) -> Result<(Profile, Arc<ConnectionSetup>, Connection), Box<dyn std::error::Error>> {
    signed_in_profile_with(name, backend, expires_in, activate, STORED)
}

/// [`signed_in_profile`] holding `stored` as its listing.
fn signed_in_profile_with(
    name: &str,
    backend: &str,
    expires_in: i64,
    activate: bool,
    stored: &str,
) -> Result<(Profile, Arc<ConnectionSetup>, Connection), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!(
        "grapt-chatgpt-discovery-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    grapt_login::profile_security::isolate_test_keystore()?;
    crate::connection_setup::first_use::initialize_empty_profile(&dir)?;
    let id = ProviderId::new("chatgpt").ok_or("provider")?;
    let (credential_file, discovery_file) = next_key_files(&id, None, "fixture")?;
    let binding = DestinationBinding::oauth(
        ApiDestination::parse(backend)?,
        OAuthRefreshDestination::parse(backend)?,
    );
    let connection = Connection {
        id: id.clone(),
        catalog_provider: ProviderId::new("openai").ok_or("catalog")?,
        family: Family::ChatgptCodex,
        method: AuthMethod::OauthDevice,
        label: "ChatGPT fixture".into(),
        endpoint: Some(backend.into()),
        watsonx_project: None,
        account: AccountId::new("account-a").ok_or("account")?,
        route: ModelRouteId::new("responses").ok_or("route")?,
        credential_version: CredentialVersion::new("oauth-fixture").ok_or("version")?,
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
    };
    let mut store = Store::open(&dir)?;
    let mut records = store.load()?.ok_or("connection metadata absent")?;
    records.connections.push(connection.clone());
    records.default_model = Some(DefaultModel {
        provider: id.clone(),
        model: ModelId::new("gpt-5.6").ok_or("model")?,
        variant: None,
    });
    let now = grapt_store::SystemClock.now();
    let tokens = chatgpt::Tokens {
        access: "fixture-access".into(),
        refresh: "fixture-refresh".into(),
        expires_at: Timestamp::from_millis(now.as_millis() + expires_in),
        account: "account-a".into(),
    };
    store.install_oauth_with(
        &records,
        &id,
        VaultSecret::oauth(tokens)?,
        &binding,
        backend,
        stored.as_bytes(),
        now,
        || Ok(()),
    )?;
    drop(store);
    let limits = crate::providers::limits::ProductionProviderLimits {
        connect: Duration::from_secs(5),
        response_head: Duration::from_secs(5),
        active_attempts: std::num::NonZeroUsize::new(1).ok_or("zero limit")?,
        child_attempts: std::num::NonZeroUsize::new(1).ok_or("zero limit")?,
    };
    let hub = crate::application::event_hub()?;
    let (owner, driver) = if activate {
        ConnectionSetup::pending(&dir, hub, limits, false)
    } else {
        ConnectionSetup::administration(&dir, hub, limits, false)
    };
    Ok((Profile(dir, driver), owner, connection))
}

/// Every top-level profile file but the connection's listing: the sealed
/// sign-in, its derived credential and the connection metadata among them.
fn other_files(
    root: &Path,
    connection: &Connection,
) -> std::io::Result<std::collections::BTreeMap<std::ffi::OsString, Vec<u8>>> {
    let mut files = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.file_name() != *connection.discovery_file {
            files.insert(entry.file_name(), std::fs::read(entry.path())?);
        }
    }
    Ok(files)
}

#[tokio::test]
async fn a_listing_from_an_older_client_version_is_refetched_once() -> TestResult {
    let (base, mut heads) = backend(vec![reply("200 OK", LIVE)]).await?;
    let (profile, owner, connection) = signed_in_profile("refetch", &base, DAY, false)?;
    let before = other_files(&profile.0, &connection)?;
    let client = chatgpt::loopback_client(&base)?;
    assert_eq!(
        owner.refresh_chatgpt_discovery(&client).await,
        Vec::<String>::new()
    );
    let head = heads.recv().await.ok_or("no discovery request")?;
    assert!(head.starts_with(&format!(
        "GET /models?client_version={} ",
        chatgpt::CODEX_COMPATIBILITY_VERSION
    )));
    let listing: Value =
        serde_json::from_slice(&std::fs::read(profile.0.join(&connection.discovery_file))?)?;
    assert!(listing["models"]
        .as_array()
        .ok_or("models")?
        .iter()
        .any(|row| row["slug"] == "gpt-6.2-sol"));
    assert_eq!(
        listing[chatgpt::CLIENT_VERSION_FIELD],
        chatgpt::CODEX_COMPATIBILITY_VERSION
    );
    assert_eq!(other_files(&profile.0, &connection)?, before);
    // A current listing asks nothing; the backend has no reply left to give.
    assert_eq!(
        owner.refresh_chatgpt_discovery(&client).await,
        Vec::<String>::new()
    );
    assert!(heads.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn invalid_inventory_or_unreadable_configuration_keeps_the_working_cache() -> TestResult {
    let duplicate = LIVE.replace("[]", r#"[{"effort":"low"},{"effort":"low"}]"#);
    let zero = LIVE.replace("272000", "0");
    let (base, _) = backend(vec![
        reply("200 OK", &duplicate),
        reply("200 OK", &zero),
        reply("200 OK", LIVE),
    ])
    .await?;
    let (profile, owner, connection) = signed_in_profile("invalid-candidate", &base, DAY, false)?;
    let listing = profile.0.join(connection.discovery_file);
    let cached = std::fs::read(&listing)?;
    let client = chatgpt::loopback_client(&base)?;
    for index in 0..3 {
        if index == 2 {
            std::fs::write(profile.0.join("grapt.jsonc"), "{")?;
        }
        let refused = owner.refresh_chatgpt_discovery(&client).await;
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(std::fs::read(&listing)?, cached);
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_refetch_keeps_the_cached_listing() -> TestResult {
    let (base, _heads) = backend(vec![reply("503 Service Unavailable", "{}")]).await?;
    let (profile, owner, connection) = signed_in_profile("failure", &base, DAY, false)?;
    let listing = profile.0.join(&connection.discovery_file);
    let cached = std::fs::read(&listing)?;
    let client = chatgpt::loopback_client(&base)?;
    let refused = owner.refresh_chatgpt_discovery(&client).await;
    assert_eq!(refused.len(), 1);
    assert_eq!(std::fs::read(&listing)?, cached);
    Ok(())
}

#[tokio::test]
async fn test_builds_never_start_a_refresh_on_their_own() -> TestResult {
    let (base, mut heads) = backend(vec![reply("200 OK", LIVE)]).await?;
    let (_profile, owner, _connection) = signed_in_profile("unasked", &base, DAY, false)?;
    assert!(owner
        .start_chatgpt_discovery_refresh(&tokio::runtime::Handle::current())
        .is_none());
    assert!(heads.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn an_expired_sign_in_keeps_the_cache_and_asks_nothing() -> TestResult {
    let (base, mut heads) = backend(vec![reply("200 OK", LIVE)]).await?;
    let (profile, owner, connection) = signed_in_profile("expired", &base, -DAY, false)?;
    let listing = profile.0.join(&connection.discovery_file);
    let cached = std::fs::read(&listing)?;
    let refused = owner
        .refresh_chatgpt_discovery(&chatgpt::loopback_client(&base)?)
        .await;
    assert!(refused.len() == 1 && refused[0].contains("expired"));
    assert_eq!(std::fs::read(&listing)?, cached);
    assert!(heads.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn a_listing_without_the_selected_model_keeps_the_cache() -> TestResult {
    let dropped = r#"{"models":[{"slug":"gpt-6.2-sol","visibility":"list"}]}"#;
    let (base, _heads) = backend(vec![reply("200 OK", dropped)]).await?;
    let (profile, owner, connection) = signed_in_profile("dropped", &base, DAY, false)?;
    let listing = profile.0.join(&connection.discovery_file);
    let cached = std::fs::read(&listing)?;
    let refused = owner
        .refresh_chatgpt_discovery(&chatgpt::loopback_client(&base)?)
        .await;
    assert!(refused.len() == 1 && refused[0].contains("gpt-5.6"));
    assert_eq!(std::fs::read(&listing)?, cached);
    Ok(())
}

/// The stored default stays offered, but the profile's effective
/// configuration also falls back to a model the replacement drops: committing
/// it would stop the next start, so the working listing is kept.
#[tokio::test]
async fn a_listing_without_a_configured_fallback_model_keeps_the_cache() -> TestResult {
    const BOTH: &str = r#"{"models":[{"slug":"gpt-5.6","context_window":272000,"supported_reasoning_levels":[]},{"slug":"gpt-6.2-sol","context_window":272000,"supported_reasoning_levels":[]}]}"#;
    let (base, mut heads) = backend(vec![reply("200 OK", STORED); 2]).await?;
    let (profile, owner, connection) =
        signed_in_profile_with("dropped-fallback", &base, DAY, false, BOTH)?;
    let path = profile.0.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let client = chatgpt::loopback_client(&base)?;
    let permit = owner.operations.acquire().await?;
    let refresh = owner.refresh_chatgpt_discovery(&client);
    tokio::pin!(refresh);
    tokio::select! {
        _ = heads.recv() => (),
        result = &mut refresh => panic!("refresh completed before configuration change: {result:?}"),
    }
    config["fallback_chain"] = json!([{"provider":"chatgpt","model":"gpt-6.2-sol"}]);
    std::fs::write(&path, serde_json::to_vec(&config)?)?;
    drop(permit);
    let listing = profile.0.join(&connection.discovery_file);
    let cached = std::fs::read(&listing)?;
    let refused = refresh.await;
    assert!(
        refused.len() == 1 && refused[0].contains("gpt-6.2-sol"),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&listing)?, cached);
    config["fallback_chain"] = json!([]);
    config["agents"] = json!({"helper":{"model":"chatgpt/gpt-6.2-sol"}});
    std::fs::write(&path, serde_json::to_vec(&config)?)?;
    let refused = owner.refresh_chatgpt_discovery(&client).await;
    assert!(
        refused.len() == 1 && refused[0].contains("gpt-6.2-sol"),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&listing)?, cached);
    grapt_platform::PublishedConfig::load(&profile.0)?;
    Ok(())
}

#[tokio::test]
async fn a_project_disabling_a_global_agent_cannot_drop_its_model() -> TestResult {
    let (base, _heads) = backend(vec![reply("200 OK", STORED)]).await?;
    let (profile, owner, connection) =
        signed_in_profile_with("global-agent", &base, DAY, false, LIVE)?;
    let project = profile.0.join(".grapt");
    std::fs::create_dir_all(&project)?;
    let path = profile.0.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    config["agents"] = json!({"helper":{"model":"chatgpt/gpt-6.2-sol"}});
    std::fs::write(&path, serde_json::to_vec(&config)?)?;
    std::fs::write(
        project.join("grapt.jsonc"),
        r#"{"agents":{"helper":{"disabled":true}}}"#,
    )?;
    let local = crate::agent_definitions::Catalog::read(&profile.0, &profile.0)?;
    assert!(local
        .definitions
        .get("helper")
        .is_some_and(|agent| agent.disabled));
    let listing = profile.0.join(connection.discovery_file);
    let cached = std::fs::read(&listing)?;
    let refused = owner
        .refresh_chatgpt_discovery(&chatgpt::loopback_client(&base)?)
        .await;
    assert!(
        refused.len() == 1 && refused[0].contains("gpt-6.2-sol"),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&listing)?, cached);
    Ok(())
}

#[tokio::test]
async fn a_listing_fetched_for_a_replaced_connection_is_not_written() -> TestResult {
    let (base, _heads) = backend(Vec::new()).await?;
    let (profile, _owner, connection) = signed_in_profile("replaced", &base, DAY, false)?;
    let listing = profile.0.join(&connection.discovery_file);
    let cached = std::fs::read(&listing)?;
    let mut slot = connection.clone();
    slot.discovery_file = "connect-fixture-b.json".into();
    let mut version = connection.clone();
    version.credential_version = CredentialVersion::new("oauth-reconnected").ok_or("version")?;
    let mut account = connection.clone();
    account.account = AccountId::new("account-b").ok_or("account")?;
    let mut removed = connection.clone();
    removed.id = ProviderId::new("removed").ok_or("provider")?;
    for fetched in [slot, version, account, removed] {
        let mut store = Store::open(&profile.0)?;
        assert!(store
            .refresh_oauth_listing(&fetched, LIVE.as_bytes())
            .is_err());
    }
    assert_eq!(std::fs::read(&listing)?, cached);
    Ok(())
}

fn saw_providers_changed(
    sub: &grapt_api::wire::DogfoodEventSubscription,
) -> Result<bool, Box<dyn std::error::Error>> {
    sub.cancel();
    while let Some(frame) = sub.next_frame()? {
        if std::str::from_utf8(&frame)?.contains("\"type\":\"providers.changed\"") {
            return Ok(true);
        }
    }
    Ok(false)
}

#[tokio::test]
async fn a_selection_waits_for_the_refresh_and_admits_its_model_without_restarting() -> TestResult {
    use crate::application::selection;
    use grapt_connections::store::InstallCommit;
    use grapt_platform::profile_configuration::ConnectionChange;
    let (base, _heads) = backend(vec![reply("200 OK", LIVE)]).await?;
    let (mut profile, owner, _connection) = signed_in_profile("live", &base, DAY, true)?;
    let records = Store::read_snapshot(&owner.root)?.ok_or("connections absent")?;
    let prepared = owner.prepare_generation(&records)?;
    let approval = ConnectionChange::prepare(&owner.root, Some(&records), &records)?;
    let first_events = owner.hub.subscribe_host()?;
    let commit = InstallCommit {
        durability_error: None,
        cleanup_error: None,
    };
    owner.publish_generation(prepared, approval, commit)?;
    assert!(profile.1.try_recv().is_ok() && saw_providers_changed(&first_events)?);
    let app = owner
        .application
        .lock()
        .map_err(|_| "slot")?
        .clone()
        .ok_or("app")?;
    let dir = profile.0.to_str().ok_or("profile")?.to_owned();
    let seed = grapt_session::SessionSeed::new(app.catalog_snapshot().project.clone(), dir, "s")?;
    let session = app.create_session_record(&seed)?;
    let selected = json!({"providerID":"chatgpt","id":"gpt-6.2-sol"});
    assert!(selection::resolve_model(&app, &selected).is_err());
    let announced = app.providers.begin_refresh();
    let (app1, sel1) = (Arc::clone(&app), selected.clone());
    let waiting = tokio::spawn(async move { selection::resolve_model_settled(&app1, &sel1).await });
    let (app2, sid) = (Arc::clone(&app), session.clone());
    let dto: grapt_api::wire::SessionModelSelectDto =
        serde_json::from_value(json!({"model": selected}))?;
    let subagent =
        tokio::spawn(async move { selection::subagent_set(&app2, sid, Some(dto)).await });
    let advisories = app.hub.subscribe_host()?;
    assert!(owner
        .refresh_chatgpt_discovery(&chatgpt::loopback_client(&base)?)
        .await
        .is_empty());
    assert!(saw_providers_changed(&advisories)?);
    drop(announced);
    waiting.await??;
    subagent.await?.map_err(|e| format!("{e:?}"))?;
    let stored = app.inbox_gateway().exclusive_blocking(move |inbox| {
        grapt_session::selection::subagent_model(inbox.store().connection(), &session)
    })??;
    assert_eq!(
        stored.as_ref().map(|m| &m["id"]),
        Some(&json!("gpt-6.2-sol"))
    );
    selection::resolve_model(&app, &selected)?;
    Ok(())
}
