use super::*;
use grapt_connections::store::{next_key_files, DefaultModel};
use grapt_login::vault::{
    ApiDestination, DestinationBinding, OAuthRefreshDestination, VaultSecret,
};
use grapt_types::{
    AccountId, CredentialVersion, ModelId, ModelRouteId, PolicyVersion, ProviderId, Timestamp,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A listing an older build stored: no client version, fetched long ago.
const STORED: &str =
    r#"{"models":[{"slug":"gpt-5.6","context_window":272000,"supported_reasoning_levels":[]}]}"#;
const LIVE: &str = r#"{"models":[{"slug":"gpt-5.6","context_window":272000,"supported_reasoning_levels":[]},{"slug":"gpt-6.2-sol","visibility":"list","minimal_client_version":"0.174.0","supported_reasoning_levels":[]}]}"#;

struct Profile(PathBuf);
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
    let profile = Profile(std::env::temp_dir().join(format!(
        "grapt-chatgpt-discovery-{name}-{}",
        std::process::id()
    )));
    let _ = std::fs::remove_dir_all(&profile.0);
    grapt_login::profile_security::isolate_test_keystore()?;
    crate::connection_setup::first_use::initialize_empty_profile(&profile.0)?;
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
    let mut store = Store::open(&profile.0)?;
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
        STORED.as_bytes(),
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
    let (owner, _driver) = if activate {
        ConnectionSetup::pending(&profile.0, hub, limits, false)
    } else {
        ConnectionSetup::administration(&profile.0, hub, limits, false)
    };
    Ok((profile, owner, connection))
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

#[tokio::test]
async fn a_selection_waits_for_the_refresh_and_admits_its_model_without_restarting() -> TestResult {
    let (base, _heads) = backend(vec![reply("200 OK", LIVE)]).await?;
    let (_profile, owner, _connection) = signed_in_profile("live", &base, DAY, true)?;
    let records = Store::read_snapshot(&owner.root)?.ok_or("connections absent")?;
    let crate::connection_setup::install::Prepared::First(application, _driver) =
        owner.prepare_generation(&records)?
    else {
        return Err("the first generation did not open an application".into());
    };
    *owner.application.lock().map_err(|_| "application slot")? = Some(Arc::clone(&application));
    let selected = json!({"providerID":"chatgpt","id":"gpt-6.2-sol"});
    assert!(crate::application::selection::resolve_model(&application, &selected).is_err());
    // A selection made while the refresh is announced waits for its models.
    let announced = application.providers.begin_refresh();
    let waiting = {
        let (application, selected) = (Arc::clone(&application), selected.clone());
        tokio::spawn(async move {
            crate::application::selection::resolve_model_settled(&application, &selected).await
        })
    };
    let advisories = application.hub.subscribe_host()?;
    let refused = owner
        .refresh_chatgpt_discovery(&chatgpt::loopback_client(&base)?)
        .await;
    assert_eq!(refused, Vec::<String>::new());
    // Connected clients hear that the published providers changed.
    advisories.cancel();
    let mut kinds = Vec::new();
    for _ in 0..64 {
        let Some(frame) = advisories.next_frame()? else {
            break;
        };
        kinds.extend(std::str::from_utf8(&frame)?.lines().filter_map(|line| {
            let event: serde_json::Value =
                serde_json::from_str(line.strip_prefix("data:")?.trim()).ok()?;
            event["type"].as_str().map(str::to_owned)
        }));
    }
    assert!(
        kinds.iter().any(|kind| kind == "providers.changed"),
        "{kinds:?}"
    );
    drop(announced);
    waiting.await??;
    crate::application::selection::resolve_model(&application, &selected)?;
    Ok(())
}
