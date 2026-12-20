//! Real profile persistence and a bounded loopback token issuer.
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine;
use grapt_platform::{CredentialResolutionRequest, PlatformOwner};
use grapt_types::Timestamp;
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

const NOW: i64 = 1_800_000_000_000;
const HOUR: i64 = 3_600_000;
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Debug)]
struct Fixed;
impl ClockAuthority for Fixed {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(NOW)
    }
}

struct Profile(PathBuf);
impl Profile {
    fn new(label: &str, expiry: i64) -> TestResult<Self> {
        let root =
            std::env::temp_dir().join(format!("grapt-live-owner-{label}-{}", std::process::id()));
        if root.exists() {
            std::fs::remove_dir_all(&root)?;
        }
        std::fs::create_dir(&root)?;
        grapt_login::profile_security::isolate_test_keystore()?;
        std::fs::write(root.join("grapt.jsonc"), serde_json::json!({
            "store":{"authority":"initialize"},"product":{"build":"live-credential-tests"},
            "provider":{"id":"openai","model":"gpt-5.6","base_model":"gpt-5.6",
                "family":"gpt-5","protocol_family":"chatgpt-codex","route":"responses","account":"account-a",
                "credential_version":chatgpt::SIGN_IN_CREDENTIAL_VERSION,"policy_version":"live-credentials-v1","variants":[]}
        }).to_string())?;
        chatgpt::save(&root, &tokens("account-a", "first-wire-token", expiry))?;
        Ok(Self(root))
    }
}
impl Drop for Profile {
    fn drop(&mut self) {
        let _result = std::fs::remove_dir_all(&self.0);
    }
}

fn tokens(account: &str, access: &str, expiry: i64) -> chatgpt::Tokens {
    chatgpt::Tokens {
        access: access.into(),
        refresh: "first-refresh-token".into(),
        expires_at: Timestamp::from_millis(expiry),
        account: account.into(),
    }
}

fn answer(expiry: i64) -> String {
    answer_for("account-a", expiry)
}

fn answer_for(account: &str, expiry: i64) -> String {
    let encoded = |value: serde_json::Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
    };
    let token = format!(
        "{}.{}.sig",
        encoded(serde_json::json!({"alg":"none"})),
        encoded(serde_json::json!({"exp":expiry/1000,"chatgpt_account_id":account}))
    );
    serde_json::json!({"access_token":token,"refresh_token":"second-refresh-token"}).to_string()
}

struct Issuer {
    base: String,
    calls: Arc<AtomicUsize>,
    grants: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Issuer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Issuer {
    async fn start(replies: Vec<String>) -> TestResult<Self> {
        Self::with_hold(replies, None).await
    }

    async fn with_hold(
        replies: Vec<String>,
        hold: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    ) -> TestResult<Self> {
        assert!(replies.len() <= 8);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let grants = Arc::new(Mutex::new(Vec::new()));
        let recorded = grants.clone();
        let mut replies: VecDeque<_> = replies.into();
        let task = tokio::spawn(async move {
            for _ in 0..8 {
                let (mut stream, _) = listener
                    .accept()
                    .await
                    .unwrap_or_else(|error| panic!("issuer accept: {error}"));
                let mut bytes = Vec::new();
                let mut complete = false;
                for _ in 0..32 {
                    let mut buffer = [0; 1024];
                    let size = stream
                        .read(&mut buffer)
                        .await
                        .unwrap_or_else(|error| panic!("issuer read: {error}"));
                    assert!(size > 0, "issuer request ended before its body");
                    bytes.extend_from_slice(&buffer[..size]);
                    let request = String::from_utf8_lossy(&bytes);
                    if let Some((head, body)) = request.split_once("\r\n\r\n") {
                        let length = head
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length: ")
                                    .and_then(|value| value.parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if body.len() >= length {
                            complete = true;
                            break;
                        }
                    }
                }
                assert!(
                    complete,
                    "issuer request exceeded its bound before completion"
                );
                assert!(bytes.len() <= 32 * 1024);
                assert!(String::from_utf8_lossy(&bytes).starts_with("POST /oauth/token "));
                let number = observed.fetch_add(1, Ordering::SeqCst);
                let request = String::from_utf8_lossy(&bytes);
                let (_, body) = request
                    .split_once("\r\n\r\n")
                    .unwrap_or_else(|| panic!("issuer request has no body"));
                recorded
                    .lock()
                    .unwrap_or_else(|_| panic!("issuer record poisoned"))
                    .push(body.to_owned());
                if let Some((consumed, release)) = &hold {
                    if number == 0 {
                        consumed.notify_one();
                        release.notified().await;
                    }
                }
                let reply = replies.pop_front().unwrap_or_else(|| "{}".into());
                // A reply that is already a whole response, a refusal, is sent as it stands.
                let response = if reply.starts_with("HTTP/") {
                    reply
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    )
                };
                stream
                    .write_all(response.as_bytes())
                    .await
                    .unwrap_or_else(|error| panic!("issuer write: {error}"));
            }
        });
        Ok(Self {
            base,
            calls,
            grants,
            task,
        })
    }
}

fn client(timeout: Option<Duration>) -> TestResult<SignInClient> {
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_platform_verifier()?
    .with_no_client_auth();
    let builder = SignInClient::builder()
        .no_proxy()
        .use_preconfigured_tls(tls);
    let builder = match timeout {
        Some(timeout) => builder.timeout(timeout),
        None => builder,
    };
    Ok(builder.build()?)
}

#[tokio::test]
async fn service_startup_leaves_a_non_primary_renewal_to_its_first_request() -> TestResult {
    let (profile, files) = two_connection_profile("service-startup-secondary").await?;
    let config = grapt_platform::PublishedConfig::load(&profile.0)?;
    let primary = chatgpt::load(&profile.0)?;
    let issuer = Issuer::start(vec![answer(NOW + 72 * HOUR)]).await?;
    crate::compose::renewal::renew(
        &profile.0,
        &config,
        None,
        &client(Some(Duration::from_secs(3)))?,
        &issuer.base,
        std::sync::Arc::new(Fixed),
    )
    .await?;
    // Its rotating grant is exchanged only by a request, under the ordinary
    // client bounds, never by start.
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 0);
    assert_eq!(chatgpt::load(&profile.0)?, primary);
    assert_eq!(
        files.load(&profile.0)?.ok_or("work sign-in")?.refresh,
        "first-refresh-token"
    );
    Ok(())
}

/// A profile whose primary `openai` sign-in expires in 72 hours and whose
/// additional `work` sign-in expires in one; both share one model listing.
async fn two_connection_profile(label: &str) -> TestResult<(Profile, chatgpt::SignInFiles)> {
    use std::io::Write;
    let profile = Profile::new(label, NOW + 72 * HOUR)?;
    grapt_login::profile_security::protect_directory(&profile.0)?;
    let files = chatgpt::SignInFiles::new("work.oauth.json", "work.credential")?;
    chatgpt::complete_sign_in_with_files(
        &profile.0,
        &files,
        &tokens("account-a", "work-before", NOW + HOUR),
        Timestamp::from_millis(NOW),
    )
    .await?;
    let path = profile.0.join("connections.json");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&path)?;
    grapt_login::profile_security::protect_new_private_file(&path, &file)?;
    file.write_all(serde_json::json!({"schema":"secode.connections.v1", "connections":[
        {"id":"openai", "catalog_provider":"openai", "family":"chatgpt-codex", "method":{"kind":"oauth-device"},
         "label":"Personal", "endpoint":null, "account":"account-a", "route":"responses", "credential_version":"chatgpt-oauth-v1",
         "policy_version":"policy", "credential_file":"provider.credential", "discovery_file":"account-models.json", "oauth_file":"chatgpt.oauth.json"},
        {"id":"work", "catalog_provider":"openai", "family":"chatgpt-codex", "method":{"kind":"oauth-device"},
         "label":"Work", "endpoint":null, "account":"account-a", "route":"work-route", "credential_version":"work-oauth-v1",
         "policy_version":"policy", "credential_file":"work.credential", "discovery_file":"work-models.json", "oauth_file":"work.oauth.json"}
    ], "default_model":{"provider_id":"openai", "id":"gpt-5.6", "variant":null}}).to_string().as_bytes())?;
    drop(file);
    let listing = serde_json::json!({"models":[{"slug":"gpt-5.6", "context_window":128000, "supported_reasoning_levels":[]}]}).to_string();
    for name in ["account-models.json", "work-models.json"] {
        std::fs::write(profile.0.join(name), &listing)?;
    }
    Ok((profile, files))
}

#[tokio::test]
async fn a_changed_handover_build_refuses_before_startup_renewal() -> TestResult {
    let profile = Profile::new("startup-changed-handover-build", NOW + HOUR)?;
    let state_before = std::fs::read(profile.0.join(chatgpt::STATE_FILE))?;
    let credential_before = std::fs::read(profile.0.join(chatgpt::CREDENTIAL_FILE))?;
    let issuer = Issuer::start(vec![answer(NOW + 72 * HOUR)]).await?;
    let config = grapt_platform::PublishedConfig::load(&profile.0)?;
    let refusal = crate::compose::renewal::renew(
        &profile.0,
        &config,
        Some("retained-old-build"),
        &client(Some(Duration::from_secs(3)))?,
        &issuer.base,
        std::sync::Arc::new(Fixed),
    )
    .await
    .err()
    .ok_or("changed build admitted renewal")?;
    assert!(refusal
        .to_string()
        .contains(&grapt_platform::PlatformRefusal::HandoverBuildChanged.to_string()));
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read(profile.0.join(chatgpt::STATE_FILE))?,
        state_before
    );
    assert_eq!(
        std::fs::read(profile.0.join(chatgpt::CREDENTIAL_FILE))?,
        credential_before
    );
    Ok(())
}

fn owner(profile: &Profile, issuer: &Issuer) -> TestResult<LiveCredentials> {
    owner_with_client(profile, issuer, client(Some(Duration::from_secs(3)))?)
}

fn owner_with_client(
    profile: &Profile,
    issuer: &Issuer,
    client: SignInClient,
) -> TestResult<LiveCredentials> {
    published_owner(profile, issuer, client, &mut Default::default())
}

fn published_owner(
    profile: &Profile,
    issuer: &Issuer,
    client: SignInClient,
    histories: &mut crate::providers::generation::RenewalHistories,
) -> TestResult<LiveCredentials> {
    let platform = match PlatformOwner::prepare(&profile.0) {
        Ok(value) => value,
        Err(_) if profile.0.join("database.sqlite3").is_file() => {
            let path = profile.0.join("grapt.jsonc");
            std::fs::write(
                &path,
                std::fs::read_to_string(&path)?.replace("initialize", "migrate"),
            )?;
            PlatformOwner::prepare(&profile.0)?
        }
        Err(error) => return Err(error.into()),
    };
    let parts = platform.into_provider_parts()?;
    let (_store, targets, _, authority, _) = parts.into_components();
    let target = targets.issue()?;
    let request = CredentialResolutionRequest::new(
        &target,
        authority.record().clone(),
        ProtocolFamily::ChatGptCodex,
        authority.placement(),
    );
    let (_initial, source) = authority.into_refreshable(request)?;
    let owner = LiveCredentials::open(
        source,
        ProtocolFamily::ChatGptCodex,
        histories.for_target(&target),
        Arc::new(Fixed),
    )?;
    {
        let mut slot = owner.slot();
        let sign_in = slot
            .state
            .as_mut()
            .and_then(|state| state.sign_in.as_mut())
            .ok_or("missing sign-in")?;
        sign_in.client = client;
        sign_in.issuer = issuer.base.clone();
    }
    Ok(owner)
}

#[tokio::test]
async fn catalog_republication_keeps_both_refusals_until_the_grant_changes() -> TestResult {
    let profile = Profile::new("republished", NOW + 1_000)?;
    let issuer = Issuer::start(vec![
        answer(NOW + 30_000),
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 25\r\n\r\n{\"error\":\"invalid_grant\"}"
            .into(),
        answer(NOW + HOUR),
    ])
    .await?;
    let http = client(Some(Duration::from_secs(3)))?;
    let mut histories = crate::providers::generation::RenewalHistories::default();
    let original = published_owner(&profile, &issuer, http.clone(), &mut histories)?;
    let replacement = original.current().await?.revision;
    let reopen = || published_owner(&profile, &issuer, http.clone(), &mut histories.clone());
    let mut published = reopen()?;
    // An old opener may receive its response after the new catalog is live.
    original.rejected(replacement);
    let revision = published.current().await?.revision;
    assert!(!published.recover(revision).await?);
    let clock = Arc::new(Advancing(std::sync::atomic::AtomicI64::new(NOW + 30_000)));
    published.clock = clock.clone();
    assert!(matches!(
        published.current().await,
        Err(CredentialRenewalRefusal::Expired)
    ));
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
    for (refresh, calls) in [("new-grant", 2), ("new-grant", 2), ("repaired", 3)] {
        let mut tokens = chatgpt::load(&profile.0)?.ok_or("sign-in")?;
        tokens.refresh = refresh.into();
        chatgpt::save(&profile.0, &tokens)?;
        let mut next = reopen()?;
        next.clock = clock.clone();
        let current = next.current().await;
        if calls == 2 {
            assert!(matches!(current, Err(CredentialRenewalRefusal::Expired)));
        } else {
            current?;
        }
        assert_eq!(issuer.calls.load(Ordering::SeqCst), calls);
    }
    Ok(())
}

#[tokio::test]
async fn concurrent_rejections_refresh_once_and_a_rejected_replacement_cannot_loop() -> TestResult {
    let profile = Profile::new("concurrent", NOW + HOUR)?;
    let issuer = Issuer::start(vec![answer(NOW + 24 * HOUR), answer(NOW + 48 * HOUR)]).await?;
    let owner = owner(&profile, &issuer)?;
    let before = owner.current().await?.revision;
    let (left, right) = tokio::join!(owner.recover(before), owner.recover(before));
    assert!(left? && right?);
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
    let after = owner.current().await?.revision;
    assert_ne!(after, before);
    owner.accepted(before).await?; // A late old success cannot clear the new guard.
    assert!(!owner.recover(after).await?);
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
    owner.accepted(after).await?;
    assert!(owner.recover(after).await?);
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 2);
    Ok(())
}

#[test]
fn a_configured_sign_in_cannot_fall_back_to_a_bare_credential_file() -> TestResult {
    let profile = Profile::new("missing-sign-in-generation", NOW + HOUR)?;
    let platform = PlatformOwner::prepare(&profile.0)?;
    let (_store, targets, _, authority, _) = platform.into_provider_parts()?.into_components();
    let target = targets.issue()?;
    let request = CredentialResolutionRequest::new(
        &target,
        authority.record().clone(),
        ProtocolFamily::ChatGptCodex,
        authority.placement(),
    );
    let (_initial, source) = authority.into_refreshable(request)?;
    // The published grant still requires sign-in even if the local marker
    // disappears. A surviving derived token does not replace its state owner.
    std::fs::remove_file(profile.0.join(chatgpt::STATE_FILE))?;
    std::fs::remove_file(profile.0.join("grapt.jsonc"))?;
    let result = LiveCredentials::open(
        source,
        ProtocolFamily::ChatGptCodex,
        Default::default(),
        Arc::new(Fixed),
    );
    assert_eq!(
        result.err().map(|error| error.to_string()),
        Some(chatgpt::SignInError::Unfinished.to_string()),
        "a configured sign-in fell back to a bare credential file"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_expiring_session_renews_before_the_provider_request() -> TestResult {
    let profile = Profile::new("expiry", NOW + 10_000)?;
    let consumed = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let issuer = Issuer::with_hold(
        vec![answer(NOW + 24 * HOUR)],
        Some((consumed.clone(), release.clone())),
    )
    .await?;
    // As in grapt-login's paused-clock fixtures, socket scheduling must not
    // auto-advance through an unrelated HTTP deadline. Production stays timed.
    let owner = owner_with_client(&profile, &issuer, client(None)?)?;
    let pending = owner.current();
    tokio::pin!(pending);
    tokio::select! {
        () = consumed.notified() => (),
        _ = &mut pending => panic!("renewal returned before the held issuer replied"),
    }
    tokio::time::advance(Duration::from_secs(30)).await;
    release.notify_one();
    let current = pending.await?;
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
    assert!(!owner.recover(current.revision).await?);
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn a_running_owner_refuses_an_account_switch_before_loading_its_credential() -> TestResult {
    let profile = Profile::new("account-pin", NOW + HOUR)?;
    let issuer = Issuer::start(Vec::new()).await?;
    let owner = owner(&profile, &issuer)?;
    let before = owner.current().await?.revision;
    chatgpt::save(
        &profile.0,
        &tokens("account-b", "foreign-wire-token", NOW + HOUR),
    )?;
    assert!(matches!(
        owner.current().await,
        Err(CredentialRenewalRefusal::AccountChanged)
    ));
    assert!(matches!(
        owner.recover(before).await,
        Err(CredentialRenewalRefusal::AccountChanged)
    ));
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn an_external_generation_is_reloaded_without_a_second_refresh_grant() -> TestResult {
    let profile = Profile::new("external", NOW + HOUR)?;
    let issuer = Issuer::start(Vec::new()).await?;
    let owner = owner(&profile, &issuer)?;
    let before = owner.current().await?.revision;
    chatgpt::save(
        &profile.0,
        &tokens("account-a", "external-wire-token", NOW + 24 * HOUR),
    )?;
    assert!(owner.recover(before).await?);
    let replacement = owner.current().await?.revision;
    assert_ne!(replacement, before);
    assert!(
        matches!(owner.recover(replacement).await, Ok(false)),
        "a rejected replacement reloaded from another process minted another token"
    );
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn cancellation_returns_credential_state_before_the_next_request() -> TestResult {
    let profile = Profile::new("cancelled-custody", NOW + HOUR)?;
    let issuer = Issuer::start(Vec::new()).await?;
    let owner = owner(&profile, &issuer)?;
    let initial = owner.current().await?.revision;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(profile.0.join("chatgpt.lock"))?;
    assert!(lock.try_lock().is_ok(), "fixture profile lock was not free");
    let pending = tokio::time::timeout(Duration::from_millis(20), owner.current()).await;
    assert!(
        pending.is_err(),
        "credential preparation did not wait on the held profile lock"
    );
    drop(lock);
    let next = tokio::time::timeout(Duration::from_secs(3), owner.current()).await??;
    assert_eq!(
        next.revision, initial,
        "cancellation changed the credential generation"
    );
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn late_rejections_and_successes_do_not_rearm_an_accepted_replacement() -> TestResult {
    let profile = Profile::new("late-external-callbacks", NOW + HOUR)?;
    let issuer = Issuer::start(vec![answer(NOW + 48 * HOUR)]).await?;
    let owner = owner(&profile, &issuer)?;
    let before = owner.current().await?.revision;
    chatgpt::save(
        &profile.0,
        &tokens("account-a", "external-wire-token", NOW + 24 * HOUR),
    )?;
    assert!(owner.recover(before).await?);
    let replacement = owner.current().await?.revision;
    assert!(!owner.recover(replacement).await?);
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 0);
    owner.accepted(replacement).await?;
    owner.accepted(before).await?;
    assert!(owner.recover(before).await?);
    assert!(
        owner.recover(replacement).await?,
        "a late rejection re-armed an already accepted replacement"
    );
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn a_refresh_grant_with_unchanged_access_material_is_not_submitted_repeatedly() -> TestResult
{
    let profile = Profile::new("unchanged-access", NOW + HOUR)?;
    let mut reply: serde_json::Value = serde_json::from_str(&answer(NOW + 24 * HOUR))?;
    reply["id_token"] = reply["access_token"].clone();
    reply["access_token"] = serde_json::json!("first-wire-token");
    let issuer = Issuer::start(vec![reply.to_string()]).await?;
    let mut owner = owner(&profile, &issuer)?;
    let rejected = owner.current().await?.revision;
    assert!(!owner.recover(rejected).await?);
    owner.clock = Arc::new(Advancing(std::sync::atomic::AtomicI64::new(
        NOW + 25 * HOUR,
    )));
    assert!(matches!(
        owner.current().await,
        Err(CredentialRenewalRefusal::Expired)
    ));
    assert!(
        matches!(owner.recover(rejected).await, Ok(false)),
        "an unchanged access token triggered a second refresh grant"
    );
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

async fn cancelled_grant_is_persisted(proactive: bool) -> TestResult {
    let label = if proactive {
        "cancelled-proactive-grant"
    } else {
        "timed-out-rejection-grant"
    };
    let expiry = if proactive { NOW + 10_000 } else { NOW + HOUR };
    let profile = Profile::new(label, expiry)?;
    let consumed = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let issuer = Issuer::with_hold(
        vec![answer(NOW + HOUR), answer(NOW + 2 * HOUR)],
        Some((consumed.clone(), release.clone())),
    )
    .await?;
    let owner = owner(&profile, &issuer)?;
    interrupt_held_renewal(&owner, &consumed, proactive).await?;
    assert_grant_lock_held(&profile)?;
    release.notify_one();
    let replacement = tokio::time::timeout(Duration::from_secs(3), owner.current()).await??;
    let stored = chatgpt::load(&profile.0)?.ok_or("missing rotated generation")?;
    assert_eq!(
        stored.refresh, "second-refresh-token",
        "cancelled refresh lost its rotated generation"
    );
    assert!(
        !owner.recover(replacement.revision).await?,
        "cancelled caller lost the replacement guard"
    );
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
    owner.accepted(replacement.revision).await?;
    assert!(owner.recover(replacement.revision).await?);
    assert_rotated_grants(&issuer)
}

/// Start a renewal against the held issuer, wait until the issuer has
/// consumed its refresh grant, then cancel the renewal (proactive) or let
/// its caller time out (rejected token).
async fn interrupt_held_renewal(
    owner: &LiveCredentials,
    consumed: &tokio::sync::Notify,
    proactive: bool,
) -> TestResult {
    let rejected = if proactive {
        None
    } else {
        Some(owner.current().await?.revision)
    };
    let mut pending = Box::pin(async {
        match rejected {
            Some(revision) => owner.recover(revision).await.map(|_| ()),
            None => owner.current().await.map(|_| ()),
        }
    });
    tokio::select! {
        reached = tokio::time::timeout(Duration::from_secs(3), consumed.notified()) => reached?,
        result = &mut pending => panic!("renewal returned before the held issuer replied: {result:?}"),
    }
    if proactive {
        drop(pending);
    } else {
        assert!(tokio::time::timeout(Duration::from_millis(20), pending)
            .await
            .is_err());
    }
    Ok(())
}

/// The consumed grant keeps the profile's sign-in lock until it is persisted.
fn assert_grant_lock_held(profile: &Profile) -> TestResult {
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(profile.0.join("chatgpt.lock"))?;
    assert!(
        matches!(lock.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        "cancellation released the consumed refresh grant before persistence"
    );
    Ok(())
}

/// The issuer saw the first refresh grant once, then only its rotation.
fn assert_rotated_grants(issuer: &Issuer) -> TestResult {
    let grants = issuer.grants.lock().map_err(|_| "issuer record poisoned")?;
    assert_eq!(grants.len(), 2);
    assert!(grants[0].contains("refresh_token=first-refresh-token"));
    assert!(
        grants[1].contains("refresh_token=second-refresh-token"),
        "the consumed old refresh grant was reused"
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_during_proactive_renewal_preserves_the_rotated_grant() -> TestResult {
    cancelled_grant_is_persisted(true).await
}

#[tokio::test]
async fn timeout_during_rejected_token_renewal_preserves_the_rotated_grant() -> TestResult {
    cancelled_grant_is_persisted(false).await
}

async fn short_lived_replacement_is_guarded(proactive: bool) -> TestResult {
    let label = if proactive {
        "short-proactive"
    } else {
        "short-rejected"
    };
    let profile = Profile::new(label, if proactive { NOW + 10_000 } else { NOW + HOUR })?;
    let issuer = Issuer::start(vec![answer(NOW + 30_000), answer(NOW + 2 * HOUR)]).await?;
    let owner = owner(&profile, &issuer)?;
    if !proactive {
        let initial = owner.current().await?.revision;
        assert!(owner.recover(initial).await?);
    }
    let replacement = owner.current().await?.revision;
    for _ in 0..3 {
        assert_eq!(
            owner.current().await?.revision,
            replacement,
            "a short-lived unaccepted replacement caused another proactive mint"
        );
        assert!(
            !owner.recover(replacement).await?,
            "a short-lived unaccepted replacement caused another rejection mint"
        );
    }
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
    owner.accepted(replacement).await?;
    assert_ne!(owner.current().await?.revision, replacement);
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn a_short_lived_proactive_replacement_waits_for_acceptance_before_another_mint() -> TestResult
{
    short_lived_replacement_is_guarded(true).await
}

#[tokio::test]
async fn a_short_lived_rejected_token_replacement_waits_for_acceptance_before_another_mint(
) -> TestResult {
    short_lived_replacement_is_guarded(false).await
}

#[derive(Debug)]
struct Advancing(std::sync::atomic::AtomicI64);
impl ClockAuthority for Advancing {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.0.load(Ordering::SeqCst))
    }
}

/// The request carrying a fresh replacement lost its connection before any
/// response head: neither acceptance nor rejection was observed, so once the
/// replacement actually expires a later independent prompt renews. One the
/// provider rejected is refused after its expiry, and mints nothing.
#[tokio::test]
async fn only_an_unobserved_replacement_renews_after_its_actual_expiry() -> TestResult {
    let profile = Profile::new("unobserved-expired", NOW + 10_000)?;
    let issuer = Issuer::start(vec![answer(NOW + 30_000), answer(NOW + 60_000)]).await?;
    let mut owner = owner(&profile, &issuer)?;
    let clock = Arc::new(Advancing(std::sync::atomic::AtomicI64::new(NOW)));
    owner.clock = clock.clone();
    let lost = owner.current().await?.revision;
    clock.0.store(NOW + 30_000, Ordering::SeqCst);
    let next = owner.current().await?.revision;
    assert_ne!(next, lost, "the expired unobserved replacement was reused");
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 2);
    // The provider answers the renewed replacement with a rejection.
    // Hold both the renewal permit and the worker's state through the
    // response head. Cancellation immediately afterwards cannot lose it.
    let custody = owner.acquire_state().await?;
    owner.rejected(next);
    drop(custody);
    clock.0.store(NOW + 60_000, Ordering::SeqCst);
    assert!(
        matches!(
            owner.current().await,
            Err(CredentialRenewalRefusal::Expired)
        ),
        "an expired rejected replacement was prepared for a provider request"
    );
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 2);
    Ok(())
}

#[path = "tests/startup_recovery.rs"]
mod startup_recovery;

#[path = "tests/startup_isolation.rs"]
mod startup_isolation;

#[path = "tests/generation.rs"]
mod generation;

#[tokio::test]
async fn invalid_grant_stops_expiry_retries_until_login_but_server_faults_retry() -> TestResult {
    let profile = Profile::new("expired-grant", NOW + 1000)?;
    let issuer = Issuer::start(vec![
        answer(NOW + 30_000),
        "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n".into(),
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 25\r\n\r\n{\"error\":\"invalid_grant\"}"
            .into(),
        answer(NOW + HOUR),
    ])
    .await?;
    let mut owner = owner(&profile, &issuer)?;
    owner.current().await?;
    owner.clock = Arc::new(Advancing(std::sync::atomic::AtomicI64::new(NOW + 30_000)));
    for calls in [2, 3, 3] {
        assert!(matches!(
            owner.current().await,
            Err(CredentialRenewalRefusal::Expired)
        ));
        assert_eq!(issuer.calls.load(Ordering::SeqCst), calls);
    }
    let mut replacement = chatgpt::load(&profile.0)?.ok_or("sign-in")?;
    replacement.refresh = "replacement-grant".into();
    chatgpt::save(&profile.0, &replacement)?;
    owner.current().await?;
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 4);
    Ok(())
}

/// On a single-threaded runtime, `current()` must not block the worker on
/// its synchronous source validation. Holding the source mutex in a std
/// thread makes a blocking-thread validation wait there while a concurrent
/// timer still runs; validation on the async worker would starve the timer
/// until the mutex is released.
#[tokio::test(flavor = "current_thread")]
async fn current_runs_source_validation_on_a_blocking_thread() -> TestResult {
    let profile = Profile::new("blocking-source-validation", NOW + HOUR)?;
    let issuer = Issuer::start(Vec::new()).await?;
    let owner = owner(&profile, &issuer)?;
    let source = {
        let slot = owner.slot();
        slot.state
            .as_ref()
            .ok_or("owner state missing")?
            .source
            .clone()
    };
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let timer_saw_unreleased = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (acquired_tx, acquired_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let release_thread = {
        let released = released.clone();
        let source = source.clone();
        std::thread::spawn(move || {
            let guard = match source.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let _sent = acquired_tx.send(());
            std::thread::sleep(Duration::from_millis(200));
            released.store(true, Ordering::SeqCst);
            drop(guard);
        })
    };
    acquired_rx
        .recv_timeout(Duration::from_secs(3))
        .map_err(|error| format!("source lock was not acquired: {error}"))?;
    let timer = tokio::spawn({
        let released = released.clone();
        let timer_saw_unreleased = timer_saw_unreleased.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            timer_saw_unreleased.store(!released.load(Ordering::SeqCst), Ordering::SeqCst);
        }
    });
    owner.current().await?;
    timer
        .await
        .map_err(|error| format!("timer task failed: {error}"))?;
    release_thread
        .join()
        .map_err(|_| std::io::Error::other("release thread panicked"))?;
    assert!(
        timer_saw_unreleased.load(Ordering::SeqCst),
        "current() blocked the current-thread runtime while validating its source"
    );
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn panicking_cloud_snapshot_fails_closed_on_subsequent_requests() -> TestResult {
    let profile = Profile::new("cloud-panic-fail-closed", NOW + HOUR)?;
    let issuer = Issuer::start(Vec::new()).await?;
    let owner = owner(&profile, &issuer)?;
    let token = grapt_login::watsonx::Token::from_cached(
        "cached-access-token".to_owned().into(),
        Timestamp::from_millis(NOW + HOUR),
    )
    .map_err(|error| format!("token: {error:?}"))?;
    let cloud = grapt_login::watsonx::Session::new("watsonx-api-key".to_owned(), token)
        .map_err(|error| format!("session: {error:?}"))?;

    // Install an active cloud session over a readable source (so a silent
    // fallback to bare source.current() would otherwise succeed).
    {
        let mut slot = owner.slot();
        let state = slot.state.as_mut().ok_or("owner state missing")?;
        state.sign_in = None;
        state.cloud = CloudState::Active(CloudSession::Watsonx(cloud));
    }

    let mut custody = owner
        .acquire_state()
        .await
        .map_err(|error| format!("acquire_state: {error:?}"))?;
    let panic_result = {
        let state = custody.value.as_mut().ok_or("custody state missing")?;
        cloud_current_blocking_with(state, |_, _| panic!("simulated cloud snapshot panic")).await
    };
    assert_eq!(
        panic_result.err(),
        Some(CredentialRenewalRefusal::Unavailable)
    );
    drop(custody);

    // Subsequent current() and recover() must fail closed rather than falling
    // through to bare source capture without cloud renewal.
    assert_eq!(
        owner.current().await.err(),
        Some(CredentialRenewalRefusal::Unavailable)
    );
    assert_eq!(
        owner.recover(CredentialRevision::new(1)).await,
        Err(CredentialRenewalRefusal::Unavailable)
    );
    Ok(())
}
