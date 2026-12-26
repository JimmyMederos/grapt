use super::*;
use crate::test_clock::FixedClock;
use crate::tmp_guard::Dir;
type TestResult = Result<(), Box<dyn std::error::Error>>;
fn fixture(profile: &Dir) -> Result<Arc<AuthManager>, Box<dyn std::error::Error>> {
    let store = grapt_store::EventStore::open_in_memory()?;
    Ok(AuthManager::new(
        &profile.0,
        grapt_session::inbox::InboxGatewayOwner::start(
            store,
            grapt_store::gateway::GatewayConfig::default(),
        )?
        .handle(),
        Arc::new(FixedClock(1000)),
    )?)
}
fn credential(
    resource: &str,
    generation: &str,
) -> Result<OAuthCredential, Box<dyn std::error::Error>> {
    use crate::client::oauth::{tokens::TokenGrant, OAuthMetadata};
    let metadata=OAuthMetadata::parse(br#"{"issuer":"https://auth.example","authorization_endpoint":"https://auth.example/authorize","token_endpoint":"https://auth.example/token","code_challenge_methods_supported":["S256"]}"#,"https://auth.example")?;
    Ok(OAuthCredential::from_response(&metadata,resource,"public-client",&Secret::new(br#"{"token_type":"Bearer","access_token":"held-access","refresh_token":"held-refresh"}"#.to_vec()),1000,TokenGrant::Login(generation.parse()?))?)
}
#[tokio::test]
async fn anonymous_access_does_not_discover_or_start_sign_in_and_logout_prevents_resurrection(
) -> TestResult {
    let profile = Dir::new("mcp-auth")?;
    let manager = fixture(&profile)?;
    let resource = "https://mcp.invalid/mcp";
    assert!(manager
        .bearer("docs", resource)
        .acquire(None)
        .await?
        .is_none());
    let key = AuthManager::key("docs", resource)?;
    let stale = manager.read(&key).await?.revision;
    manager.logout("docs", resource).await?;
    let logged_out = manager.read(&key).await?;
    assert_eq!(logged_out.revision, McpCredentialRevision::Stored(1));
    assert!(logged_out.value.is_none());
    assert!(manager
        .write(
            &key,
            stale,
            Some(credential(resource, "mcl_late")?.encode()?)
        )
        .await
        .is_err());
    assert!(manager
        .bearer("docs", resource)
        .acquire(None)
        .await?
        .is_none());
    Ok(())
}
#[tokio::test]
async fn committed_credentials_have_exact_alias_resource_and_login_generation() -> TestResult {
    let profile = Dir::new("mcp-auth")?;
    let manager = fixture(&profile)?;
    let resource = "https://mcp.invalid/mcp?tenant=first";
    let key = AuthManager::key("docs", resource)?;
    let credential = credential(resource, "mcl_first")?;
    manager
        .write(
            &key,
            McpCredentialRevision::Missing,
            Some(credential.encode()?),
        )
        .await?;
    let held = manager
        .bearer("docs", resource)
        .acquire(None)
        .await?
        .ok_or("missing held credential")?;
    assert_eq!(held.token.expose(), "held-access");
    assert_eq!(held.generation.as_str(), "mcl_first");
    assert_eq!(held.revision, 1);
    assert!(!format!("{held:?}").contains("held-access"));
    assert!(manager
        .bearer("other", resource)
        .acquire(None)
        .await?
        .is_none());
    assert!(manager
        .bearer("docs", "https://mcp.invalid/mcp?tenant=second")
        .acquire(None)
        .await?
        .is_none());
    manager.logout("docs", resource).await?;
    assert!(manager
        .bearer("docs", resource)
        .acquire(None)
        .await?
        .is_none());
    Ok(())
}
#[tokio::test]
async fn corrupt_stored_credentials_are_errors_and_can_be_explicitly_signed_out() -> TestResult {
    let profile = Dir::new("mcp-auth")?;
    let manager = fixture(&profile)?;
    let resource = "https://mcp.invalid/mcp";
    let key = AuthManager::key("docs", resource)?;
    manager
        .write(
            &key,
            McpCredentialRevision::Missing,
            Some(Secret::new("not-json-private".into())),
        )
        .await?;
    let error = manager
        .bearer("docs", resource)
        .acquire(None)
        .await
        .err()
        .ok_or("corrupt credential treated as absence")?;
    assert!(!error.to_string().contains("not-json-private"));
    manager.logout("docs", resource).await?;
    assert!(manager.read(&key).await?.value.is_none());
    Ok(())
}

#[tokio::test]
async fn a_misbound_stored_credential_never_releases_its_access_token() -> TestResult {
    let profile = Dir::new("mcp-auth")?;
    let manager = fixture(&profile)?;
    let resource = "https://mcp.invalid/mcp";
    let key = AuthManager::key("docs", resource)?;
    manager
        .write(
            &key,
            McpCredentialRevision::Missing,
            Some(credential("https://other.invalid/mcp", "mcl_other")?.encode()?),
        )
        .await?;
    assert!(manager
        .bearer("docs", resource)
        .acquire(None)
        .await
        .is_err());
    Ok(())
}

#[path = "tests/flow.rs"]
mod flow;

mod contention;
