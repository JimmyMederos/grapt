use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const CATALOG: &str = r#"{"p":{"id":"p","models":{"m":{"id":"m"}}}}"#;

fn limits() -> Result<crate::providers::limits::ProductionProviderLimits, Box<dyn std::error::Error>>
{
    Ok(crate::providers::limits::ProductionProviderLimits {
        connect: std::time::Duration::from_secs(5),
        response_head: std::time::Duration::from_secs(5),
        active_attempts: std::num::NonZeroUsize::new(1).ok_or("zero limit")?,
        child_attempts: std::num::NonZeroUsize::new(1).ok_or("zero limit")?,
    })
}

fn owner(root: &Path) -> Result<Arc<ConnectionSetup>, Box<dyn std::error::Error>> {
    crate::connection_setup::first_use::initialize_empty_profile(root)?;
    let (owner, _driver) =
        ConnectionSetup::administration(root, crate::application::event_hub()?, limits()?, false);
    Ok(owner)
}

/// Answer each request in turn with the next of `replies`.
async fn serve(replies: Vec<String>) -> std::io::Result<u16> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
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
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    Ok(port)
}

async fn source(replies: Vec<String>) -> std::io::Result<Source> {
    Source::loopback(serve(replies).await?, 1024 * 1024).map_err(std::io::Error::other)
}

fn ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

const UNCHANGED: &str = "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n";

fn temp(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "grapt-catalog-refresh-{name}-{}",
        std::process::id()
    ))
}

#[tokio::test]
async fn a_new_catalog_replaces_the_cache_and_a_stale_one_is_confirmed() -> TestResult {
    let root = temp("replace");
    let _ = std::fs::remove_dir_all(&root);
    let owner = owner(&root)?;
    let first = source(vec![ok(CATALOG)]).await?;
    let refreshed = owner.refresh_catalog(&first).await?;
    // No service generation exists to republish in this owner.
    assert_eq!(refreshed, Refreshed::Replaced { republished: false });
    let cached = Cached::read(&root)?.ok_or("cache absent")?;
    assert_eq!(cached.etag(), Some("\"v1\""));
    // Within the hour nothing is asked; the source here has no listener left.
    assert_eq!(owner.refresh_catalog(&first).await?, Refreshed::Current);
    cached.confirmed(0).write(&root)?;
    let second = source(vec![UNCHANGED.into()]).await?;
    assert_eq!(owner.refresh_catalog(&second).await?, Refreshed::Confirmed);
    assert!(Cached::read(&root)?.ok_or("cache absent")?.fetched_ms() > 0);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[tokio::test]
async fn an_unchanged_answer_without_a_cache_is_refused() -> TestResult {
    let root = temp("unconfirmed");
    let _ = std::fs::remove_dir_all(&root);
    let owner = owner(&root)?;
    let unchanged = source(vec![UNCHANGED.into()]).await?;
    let refused = owner.refresh_catalog(&unchanged).await;
    assert!(refused.is_err_and(|reason| reason.to_string().contains("does not have")));
    assert_eq!(Cached::read(&root)?, None);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

/// Two slots remain after the profile and supplement. The API key's
/// existing model needs the cache for its price.
fn near_limit_profile(root: &Path) -> TestResult {
    let mut profile = serde_json::json!({
        "openai":{"id":"openai","models":{"gpt-4o-mini":{
            "id":"gpt-4o-mini","limit":{"context":128000,"output":16384},
            "tool_call":true,"modalities":{"input":["text"],"output":["text"]}
        }}},
        "p":{"id":"p","models":{}}
    });
    let extra = grapt_connections::catalog::supplement_absent_from(&profile, |_, _| false)?;
    let models = profile["p"]["models"].as_object_mut().ok_or("models")?;
    for n in 1..16_384 - extra - 2 {
        models.insert(n.to_string(), serde_json::Value::Null);
    }
    std::fs::write(
        root.join("model-catalog.json"),
        serde_json::to_vec(&profile)?,
    )?;
    Ok(())
}

fn check_shared_catalog(root: &Path, first: &str, unrelated: &str, connected: &str) -> TestResult {
    let mut records = Store::read_snapshot(root)?.ok_or("connections")?;
    let key = records.connections.pop().ok_or("API key")?;
    let mut codex = key.clone();
    codex.id = grapt_types::ProviderId::new("chatgpt").ok_or("id")?;
    codex.family = grapt_connections::store::Family::ChatgptCodex;
    records.connections.push(codex);
    let first = Cached::fetched(first.as_bytes(), None, 0)?;
    let unrelated = Cached::fetched(unrelated.as_bytes(), None, 0)?;
    let connected = Cached::fetched(connected.as_bytes(), None, 0)?;
    assert!(!Change::First.affects_listings(root, &records, &first)?);
    assert!(!Change::between(Some(first), &unrelated).affects_listings(root, &records, &unrelated)?);
    let change = Change::between(Some(unrelated), &connected);
    assert!(!change.affects_listings(root, &records, &connected)?);
    records.connections.push(key);
    assert!(change.affects_listings(root, &records, &connected)?);
    assert!(Change::First.affects_listings(root, &records, &connected)?);
    let absent = Cached::fetched(CATALOG.as_bytes(), None, 0)?;
    assert!(!Change::First.affects_listings(root, &records, &absent)?);
    Ok(())
}

#[tokio::test]
async fn prices_and_global_admission_changes_republish_the_live_catalog() -> TestResult {
    use crate::connection_setup::install::{KeyInstallRequest, KeySource};
    grapt_login::profile_security::isolate_test_keystore()?;
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("profile");
    crate::connection_setup::first_use::initialize_empty_profile(&root)?;
    near_limit_profile(&root)?;
    let (owner, _driver) =
        ConnectionSetup::pending(&root, crate::application::event_hub()?, limits()?, false);
    let port = serve(vec![ok(r#"{"data":[{"id":"gpt-4o-mini"}]}"#)]).await?;
    let base = format!("http://127.0.0.1:{port}/v1");
    let provider = KeyProvider::from_id("openai")?.ok_or("openai")?;
    let key = VaultSecret::api_key(String::from("fixture-key").into())?;
    let verified = grapt_login::key::verify(&base, provider.placement(), key).await?;
    owner.install(KeyInstallRequest {
        provider,
        base: &base,
        label: "Work".into(),
        before: Store::read_snapshot(&root)?,
        source: KeySource::Vault(verified),
        connection: grapt_types::ProviderId::new("work").ok_or("connection")?,
    })?;
    let app = owner.application().ok_or("application")?;
    assert!(app.catalog_snapshot().cached_catalog.is_none());
    let mut body = serde_json::json!({"openai":{"id":"openai","models":{
        "gpt-4o-mini":{"id":"gpt-4o-mini","cost":{"input":1,"output":2}}
    }}});
    let first = body.to_string();
    body["p"] = serde_json::json!({"id":"p","models":{"m":{"id":"m"}}});
    let unrelated = body.to_string();
    body["openai"]["models"]["new"] = serde_json::json!({"id":"new"});
    let connected = body.to_string();
    body["p"]["models"]["extra"] = serde_json::json!({"id":"extra"});
    let over = body.to_string();
    check_shared_catalog(&root, &first, &unrelated, &connected)?;
    // Only p changes in the last two fetches. Its extra model takes the
    // catalog over the global limit, then its removal restores admission.
    let steps = [
        (&first, true, false),
        (&unrelated, false, false),
        (&connected, true, true),
        (&over, true, false),
        (&connected, true, true),
    ];
    let catalog = source(steps.iter().map(|(body, _, _)| ok(body)).collect()).await?;
    for (body, republished, admitted) in steps {
        let original = app.catalog_snapshot();
        assert_eq!(
            owner.refresh_catalog(&catalog).await?,
            Refreshed::Replaced { republished }
        );
        let live = app.catalog_snapshot();
        assert_eq!(Arc::ptr_eq(&original, &live), !republished);
        let cached = Cached::read(&root)?.ok_or("cache")?;
        assert!(cached.describes_same(&Cached::fetched(body.as_bytes(), None, 0)?));
        if republished {
            assert_eq!(live.cached_catalog.as_deref(), Some(&cached));
        }
        let inventory = live.inventory.as_ref().ok_or("inventory")?;
        assert_eq!(
            inventory.providers()["work"]["models"].get("new").is_some(),
            admitted
        );
        cached.confirmed(0).write(&root)?;
    }
    Ok(())
}
