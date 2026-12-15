use super::served::{container_endpoint_allowed, metadata_endpoint};
use super::{
    cache_path, from_sso, read_text, resolve, role_credentials, sso_token, sts_credentials,
    write_sso_cache, Context, Env, Failure, RefreshLock, MAX_FILE_BYTES,
};
use crate::aws::profile::Sso;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn env(pairs: &[(&'static str, &str)]) -> Env {
    Env {
        values: pairs
            .iter()
            .map(|(name, value)| (*name, Some((*value).to_owned())))
            .collect(),
    }
}

fn context<'a>(env: &'a Env, now_millis: i64) -> Result<Context<'a>, Box<dyn std::error::Error>> {
    Ok(Context {
        env,
        region: "us-east-1",
        now_millis,
        https: crate::https_client::bounded(true).map_err(|_| "https client")?,
        local: super::local_client().map_err(|_| "local client")?,
    })
}

/// Answers each connection with the next canned body and records request heads.
async fn serve(
    bodies: Vec<&'static str>,
) -> Result<(String, Arc<Mutex<Vec<String>>>), Box<dyn std::error::Error>> {
    serve_replies(bodies.into_iter().map(|body| (200, body)).collect()).await
}

/// Answers each connection with the next status and body.
async fn serve_replies(
    replies: Vec<(u16, &'static str)>,
) -> Result<(String, Arc<Mutex<Vec<String>>>), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let heads = Arc::new(Mutex::new(Vec::new()));
    let seen = heads.clone();
    tokio::spawn(async move {
        for (status, body) in replies {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte).await {
                    Ok(1) => head.push(byte[0]),
                    _ => return,
                }
            }
            if let Ok(mut heads) = seen.lock() {
                heads.push(String::from_utf8_lossy(&head).to_ascii_lowercase());
            }
            let reply = format!(
                "HTTP/1.1 {status} Reply\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    Ok((base, heads))
}

const DOCUMENT: &str = r#"{"Code":"Success","AccessKeyId":"ASIAEXAMPLE","SecretAccessKey":"synthetic-secret","Token":"synthetic-token","Expiration":"2030-01-01T00:00:00Z"}"#;

#[tokio::test]
async fn container_credentials_carry_the_authorization_token() -> TestResult {
    let (base, heads) = serve(vec![DOCUMENT]).await?;
    let env = env(&[
        (
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            &format!("{base}/credentials"),
        ),
        (
            "AWS_CONTAINER_AUTHORIZATION_TOKEN",
            "synthetic-container-auth",
        ),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ]);
    let credentials = resolve(&context(&env, 0)?, None)
        .await
        .map_err(|f| format!("{f:?}"))?;
    assert_eq!(credentials.access_key_id, "ASIAEXAMPLE");
    assert_eq!(
        credentials.session_token.as_deref().map(String::as_str),
        Some("synthetic-token")
    );
    let heads = heads.lock().map_err(|_| "heads")?;
    assert!(heads[0].starts_with("get /credentials "));
    assert!(heads[0].contains("authorization: synthetic-container-auth"));
    Ok(())
}

#[tokio::test]
async fn instance_metadata_uses_a_session_token_for_every_read() -> TestResult {
    let (base, heads) = serve(vec!["synthetic-imds-token", "fixture-role\n", DOCUMENT]).await?;
    let env = env(&[("AWS_EC2_METADATA_SERVICE_ENDPOINT", &base)]);
    let credentials = resolve(&context(&env, 0)?, None)
        .await
        .map_err(|f| format!("{f:?}"))?;
    assert_eq!(credentials.access_key_id, "ASIAEXAMPLE");
    let heads = heads.lock().map_err(|_| "heads")?;
    assert!(heads[0].starts_with("put /latest/api/token "));
    assert!(heads[0].contains("x-aws-ec2-metadata-token-ttl-seconds: 21600"));
    assert!(heads[1].starts_with("get /latest/meta-data/iam/security-credentials/ "));
    assert!(heads[2].starts_with("get /latest/meta-data/iam/security-credentials/fixture-role "));
    assert!(heads[1..]
        .iter()
        .all(|head| head.contains("x-aws-ec2-metadata-token: synthetic-imds-token")));
    Ok(())
}

#[tokio::test]
async fn metadata_requires_a_session_token_and_parseable_expiration() -> TestResult {
    let cases = [
        (
            "missing token",
            r#"{"Code":"Success","AccessKeyId":"ASIAEXAMPLE","SecretAccessKey":"synthetic-secret","Expiration":"2030-01-01T00:00:00Z"}"#,
        ),
        (
            "empty token",
            r#"{"Code":"Success","AccessKeyId":"ASIAEXAMPLE","SecretAccessKey":"synthetic-secret","Token":"","Expiration":"2030-01-01T00:00:00Z"}"#,
        ),
        (
            "missing expiration",
            r#"{"Code":"Success","AccessKeyId":"ASIAEXAMPLE","SecretAccessKey":"synthetic-secret","Token":"synthetic-token"}"#,
        ),
        (
            "unparseable expiration",
            r#"{"Code":"Success","AccessKeyId":"ASIAEXAMPLE","SecretAccessKey":"synthetic-secret","Token":"synthetic-token","Expiration":"2030-02-30T00:00:00Z"}"#,
        ),
    ];
    let mut accepted = Vec::new();
    for (case, document) in cases {
        let (base, heads) = serve(vec![
            document,
            "synthetic-imds-token",
            "fixture-role",
            document,
        ])
        .await?;
        let container = env(&[
            ("AWS_CONTAINER_CREDENTIALS_FULL_URI", &base),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ]);
        let instance = env(&[("AWS_EC2_METADATA_SERVICE_ENDPOINT", &base)]);
        for (provider, environment) in [("ECS", &container), ("IMDS", &instance)] {
            match resolve(&context(environment, 0)?, None).await {
                Ok(_) => accepted.push((provider, case)),
                Err(error) => assert_eq!(error, Failure::Unavailable, "{provider}: {case}"),
            }
        }
        assert_eq!(heads.lock().map_err(|_| "heads")?.len(), 4, "{case}");
    }
    assert!(
        accepted.is_empty(),
        "accepted malformed credentials: {accepted:?}"
    );
    Ok(())
}

#[tokio::test]
async fn nothing_configured_is_unavailable_and_an_explicit_profile_never_falls_back() -> TestResult
{
    let none = env(&[("AWS_EC2_METADATA_DISABLED", "true")]);
    assert_eq!(
        resolve(&context(&none, 0)?, None).await.err(),
        Some(Failure::Unavailable)
    );
    let ambient = env(&[
        ("AWS_ACCESS_KEY_ID", "AKIAEXAMPLEAMBIENT"),
        ("AWS_SECRET_ACCESS_KEY", "synthetic"),
        ("AWS_CONFIG_FILE", "/nonexistent/grapt/config"),
        (
            "AWS_SHARED_CREDENTIALS_FILE",
            "/nonexistent/grapt/credentials",
        ),
    ]);
    assert_eq!(
        resolve(&context(&ambient, 0)?, Some("named")).await.err(),
        Some(Failure::Unavailable)
    );
    Ok(())
}

#[test]
fn plaintext_container_endpoints_are_limited_to_local_agents() -> TestResult {
    for allowed in [
        "http://127.0.0.1:9/c",
        "http://[::1]/c",
        "http://localhost/c",
        "http://169.254.170.2/c",
        "http://169.254.170.23/c",
        "http://[fd00:ec2::23]/c",
        "https://credentials.example/c",
    ] {
        assert!(container_endpoint_allowed(&allowed.parse()?), "{allowed}");
    }
    for refused in [
        "http://credentials.example/c",
        "http://10.0.0.1/c",
        "file:///c",
    ] {
        assert!(!container_endpoint_allowed(&refused.parse()?), "{refused}");
    }
    Ok(())
}

#[test]
fn sts_and_sso_replies_yield_complete_credentials_only() -> TestResult {
    let reply = "<AssumeRoleResponse><AssumeRoleResult><Credentials>\
        <AccessKeyId>ASIAEXAMPLE</AccessKeyId><SecretAccessKey>a&amp;b&lt;c</SecretAccessKey>\
        <SessionToken>tok/en+=</SessionToken><Expiration>2030-01-01T00:00:00Z</Expiration>\
        </Credentials></AssumeRoleResult></AssumeRoleResponse>";
    let credentials = sts_credentials(reply).map_err(|f| format!("{f:?}"))?;
    assert_eq!(credentials.secret_access_key.as_str(), "a&b<c");
    assert_eq!(
        credentials.session_token.as_deref().map(String::as_str),
        Some("tok/en+=")
    );
    let partial = "<Credentials><AccessKeyId>A</AccessKeyId><SecretAccessKey>S</SecretAccessKey></Credentials>";
    assert_eq!(sts_credentials(partial).err(), Some(Failure::Unavailable));

    let sso = r#"{"roleCredentials":{"accessKeyId":"ASIASSO","secretAccessKey":"s","sessionToken":"t","expiration":1}}"#;
    assert_eq!(
        role_credentials(sso)
            .map_err(|f| format!("{f:?}"))?
            .access_key_id,
        "ASIASSO"
    );
    assert_eq!(
        role_credentials(r#"{"roleCredentials":{}}"#).err(),
        Some(Failure::Unavailable)
    );
    Ok(())
}

struct Home(PathBuf);
impl Drop for Home {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn sso_tokens_are_read_from_the_cache_and_expired_ones_refuse() -> TestResult {
    let home = Home(std::env::temp_dir().join(format!("grapt-aws-sso-{}", std::process::id())));
    let cache = home.0.join(".aws/sso/cache");
    std::fs::create_dir_all(&cache)?;
    // SHA-1 of the start URL names a legacy profile's cache file.
    let start_url = "https://example.awsapps.com/start";
    let name = crate::aws::sigv4::hex(
        ring::digest::digest(
            &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
            start_url.as_bytes(),
        )
        .as_ref(),
    );
    std::fs::write(
        cache.join(format!("{name}.json")),
        r#"{"accessToken":"synthetic-sso-token","expiresAt":"2030-01-01T00:00:00Z"}"#,
    )?;
    let sso = Sso {
        session_name: None,
        region: "us-east-1".into(),
        start_url: start_url.into(),
        account_id: "000000000000".into(),
        role_name: "Reader".into(),
    };
    let env = env(&[]);
    let home_dir = Some(home.0.clone());
    let fresh = sso_token(&context(&env, 1_800_000_000_000)?, &home_dir, &sso).await;
    assert_eq!(
        fresh.map(|token| token.to_string()),
        Ok("synthetic-sso-token".to_owned())
    );
    let expired = sso_token(&context(&env, 1_900_000_000_000)?, &home_dir, &sso).await;
    assert_eq!(expired.err(), Some(Failure::Unavailable));
    Ok(())
}

#[tokio::test]
async fn a_relative_container_path_cannot_move_the_authority_or_reach_the_token() -> TestResult {
    // The token file does not exist: a refusal that read it first would surface
    // as Unavailable, so Configuration proves the URL was refused before it.
    let missing_token = std::env::temp_dir().join("grapt-aws-absent-token-file");
    for hostile in [
        "//evil.example/creds",
        "@evil.example/creds",
        "/creds@evil.example",
        "evil.example/creds",
        "\\\\evil.example/creds",
        "/creds#@evil.example",
        "/creds\nHost: evil.example",
    ] {
        let env = env(&[
            ("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI", hostile),
            (
                "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
                &missing_token.display().to_string(),
            ),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ]);
        let refused = resolve(&context(&env, 0)?, None).await.err();
        assert_eq!(refused, Some(Failure::Configuration), "{hostile:?}");
    }
    Ok(())
}

#[tokio::test]
async fn an_sso_region_that_is_not_a_region_never_names_a_host() -> TestResult {
    let env = env(&[]);
    // No home and no cache: a region check that ran after the cache read would
    // report Unavailable rather than Configuration.
    for region in [
        "evil.example",
        "us-east-1.evil.example/x",
        "us-east-1@evil",
        "",
        "-x",
        "US-EAST-1",
    ] {
        let sso = Sso {
            session_name: None,
            region: region.into(),
            start_url: "https://example.awsapps.com/start".into(),
            account_id: "000000000000".into(),
            role_name: "Reader".into(),
        };
        let refused = from_sso(&context(&env, 0)?, &None, &sso).await.err();
        assert_eq!(refused, Some(Failure::Configuration), "{region:?}");
    }
    Ok(())
}

#[tokio::test]
async fn concurrent_cache_refreshes_each_land_without_unlinking_another() -> TestResult {
    let home =
        Home(std::env::temp_dir().join(format!("grapt-aws-sso-stage-{}", std::process::id())));
    std::fs::create_dir_all(&home.0)?;
    let path = home.0.join("token.json");
    let writes = (0..16).map(|index| {
        let path = path.clone();
        tokio::spawn(async move {
            let mut cached = serde_json::Map::new();
            cached.insert("accessToken".into(), format!("token-{index}").into());
            write_sso_cache(&path, &cached).await
        })
    });
    for write in writes.collect::<Vec<_>>() {
        write.await??;
    }
    let landed: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert!(landed["accessToken"]
        .as_str()
        .is_some_and(|token| token.starts_with("token-")));
    let leftovers = std::fs::read_dir(&home.0)?.count();
    assert_eq!(
        leftovers, 1,
        "only the cache file remains; no staging file is left behind"
    );
    Ok(())
}

#[tokio::test]
async fn reads_are_bounded_by_the_bytes_read_not_a_prior_size_check() -> TestResult {
    let home =
        Home(std::env::temp_dir().join(format!("grapt-aws-read-bound-{}", std::process::id())));
    std::fs::create_dir_all(&home.0)?;
    let path = home.0.join("large");
    let limit = usize::try_from(MAX_FILE_BYTES)?;
    std::fs::write(&path, vec![b'a'; limit])?;
    assert_eq!(read_text(&path).await?.len(), limit);
    std::fs::write(&path, vec![b'a'; limit + 1])?;
    assert!(read_text(&path).await.is_err());
    Ok(())
}

fn sso_cache_at_size(size: usize) -> serde_json::Map<String, serde_json::Value> {
    let token = "x".repeat(size - r#"{"accessToken":""}"#.len());
    serde_json::Map::from_iter([("accessToken".into(), token.into())])
}

#[tokio::test]
async fn sso_cache_at_the_read_bound_is_published_and_readable() -> TestResult {
    let home =
        Home(std::env::temp_dir().join(format!("grapt-aws-sso-limit-{}", std::process::id())));
    tokio::fs::create_dir_all(&home.0).await?;
    let path = home.0.join("token.json");
    let limit = usize::try_from(MAX_FILE_BYTES)?;
    let cached = sso_cache_at_size(limit);

    write_sso_cache(&path, &cached).await?;

    let published = read_text(&path).await?;
    assert_eq!(published.len(), limit);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&published)?,
        serde_json::Value::Object(cached)
    );
    Ok(())
}

#[tokio::test]
async fn sso_cache_one_byte_over_the_read_bound_preserves_the_existing_file() -> TestResult {
    let home =
        Home(std::env::temp_dir().join(format!("grapt-aws-sso-oversize-{}", std::process::id())));
    tokio::fs::create_dir_all(&home.0).await?;
    let path = home.0.join("token.json");
    let limit = usize::try_from(MAX_FILE_BYTES)?;
    let original = serde_json::to_vec(&sso_cache_at_size(limit))?;
    tokio::fs::write(&path, &original).await?;
    let refreshed = sso_cache_at_size(limit + 1);
    assert_eq!(serde_json::to_vec(&refreshed)?.len(), limit + 1);

    let result = write_sso_cache(&path, &refreshed).await;

    assert_eq!(tokio::fs::read(&path).await?, original);
    assert_eq!(
        result.err().map(|error| error.kind()),
        Some(std::io::ErrorKind::InvalidData)
    );
    let mut entries = tokio::fs::read_dir(&home.0).await?;
    assert_eq!(
        entries.next_entry().await?.map(|entry| entry.path()),
        Some(path)
    );
    assert!(entries.next_entry().await?.is_none());
    Ok(())
}

/// The metadata token and the credentials it returns never travel in
/// plaintext beyond the documented IMDS addresses or this machine.
#[test]
fn instance_metadata_endpoints_are_pinned_before_any_request() -> TestResult {
    for (configured, origin) in [
        ("http://169.254.169.254", "http://169.254.169.254"),
        ("http://169.254.169.254/", "http://169.254.169.254"),
        ("http://[fd00:ec2::254]", "http://[fd00:ec2::254]"),
        ("http://127.0.0.1:9", "http://127.0.0.1:9"),
        ("http://[::1]:9/", "http://[::1]:9"),
        ("http://localhost:9", "http://localhost:9"),
        ("https://imds.example", "https://imds.example"),
    ] {
        assert_eq!(
            metadata_endpoint(configured).as_deref(),
            Ok(origin),
            "{configured}"
        );
    }
    for refused in [
        "http://collector.example",
        "http://10.0.0.1",
        "http://169.254.169.253",
        "http://169.254.170.2",
        "http://[fd00:ec2::23]",
        "http://169.254.169.254.collector.example",
        "http://user:pass@169.254.169.254",
        "https://user@imds.example",
        "http://169.254.169.254/latest?redirect=http://collector.example",
        "http://169.254.169.254/#fragment",
        "http://169.254.169.254/prefix",
        "file:///etc/passwd",
        "ftp://169.254.169.254",
        "169.254.169.254",
        "",
    ] {
        assert_eq!(
            metadata_endpoint(refused),
            Err(Failure::Configuration),
            "{refused}"
        );
    }
    Ok(())
}

/// A refused endpoint is refused before any connection: no token request
/// reaches the server it names.
#[tokio::test]
async fn a_remote_plaintext_metadata_endpoint_is_never_contacted() -> TestResult {
    let (base, heads) = serve(vec!["synthetic-imds-token", "fixture-role\n", DOCUMENT]).await?;
    // The same listener, named through a path the endpoint may not carry.
    let env = env(&[(
        "AWS_EC2_METADATA_SERVICE_ENDPOINT",
        &format!("{base}/collector"),
    )]);
    assert_eq!(
        resolve(&context(&env, 0)?, None).await.err(),
        Some(Failure::Configuration)
    );
    assert!(heads.lock().map_err(|_| "heads")?.is_empty());
    Ok(())
}

fn container_env(base: &str, token: &str) -> Env {
    env(&[
        (
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            &format!("{base}/credentials"),
        ),
        ("AWS_CONTAINER_AUTHORIZATION_TOKEN", token),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ])
}

/// Temporary credentials are reused while valid, so a second request costs
/// no credential-service call; a changed environment resolves afresh.
#[tokio::test]
async fn expiring_credentials_are_reused_until_their_inputs_change() -> TestResult {
    let (base, heads) = serve(vec![DOCUMENT, DOCUMENT]).await?;
    let first = container_env(&base, "synthetic-auth-a");
    for _ in 0..2 {
        let credentials = crate::aws::cache::resolve(&context(&first, 0)?, None)
            .await
            .map_err(|f| format!("{f:?}"))?;
        assert_eq!(credentials.access_key_id, "ASIAEXAMPLE");
    }
    assert_eq!(
        heads.lock().map_err(|_| "heads")?.len(),
        1,
        "a valid credential was fetched again"
    );
    let changed = container_env(&base, "synthetic-auth-b");
    crate::aws::cache::resolve(&context(&changed, 0)?, None)
        .await
        .map_err(|f| format!("{f:?}"))?;
    assert_eq!(heads.lock().map_err(|_| "heads")?.len(), 2);
    // Within five minutes of the stated expiry it is fetched again.
    let near_expiry = 1_893_456_000_000 - 60_000;
    let (base, heads) = serve(vec![DOCUMENT, DOCUMENT]).await?;
    let late = container_env(&base, "synthetic-auth-c");
    for _ in 0..2 {
        crate::aws::cache::resolve(&context(&late, near_expiry)?, None)
            .await
            .map_err(|f| format!("{f:?}"))?;
    }
    assert_eq!(heads.lock().map_err(|_| "heads")?.len(), 2);
    Ok(())
}

/// A busy or failing credential service is retried, and if it never
/// recovers the failure is transient rather than a refused credential.
#[tokio::test]
async fn busy_credential_services_are_retried_then_transient() -> TestResult {
    let (base, heads) = serve_replies(vec![(503, ""), (429, ""), (200, DOCUMENT)]).await?;
    let recovered = container_env(&base, "synthetic-auth-retry");
    let credentials = super::resolve(&context(&recovered, 0)?, None)
        .await
        .map_err(|f| format!("{f:?}"))?;
    assert_eq!(credentials.access_key_id, "ASIAEXAMPLE");
    assert_eq!(heads.lock().map_err(|_| "heads")?.len(), 3);
    let (base, _) = serve_replies(vec![(503, ""), (503, ""), (503, "")]).await?;
    let failing = container_env(&base, "synthetic-auth-down");
    let refused = super::resolve(&context(&failing, 0)?, None).await.err();
    assert_eq!(refused, Some(Failure::Transient));
    // A refusal is not retried and is not transient.
    let (base, heads) = serve_replies(vec![(403, ""), (200, DOCUMENT)]).await?;
    let denied = container_env(&base, "synthetic-auth-denied");
    let refused = super::resolve(&context(&denied, 0)?, None).await.err();
    assert_eq!(refused, Some(Failure::Unavailable));
    assert_eq!(heads.lock().map_err(|_| "heads")?.len(), 1);
    Ok(())
}

/// A refresh that waits on another holder of the same SSO cache uses the
/// token that holder wrote instead of spending the single-use refresh token,
/// whether that holder is a task here or another process.
#[tokio::test]
async fn a_waiting_sso_refresh_reuses_the_token_another_holder_wrote() -> TestResult {
    let home =
        Home(std::env::temp_dir().join(format!("grapt-aws-sso-lock-{}", std::process::id())));
    let sso = Sso {
        session_name: Some("synthetic-session".into()),
        region: "us-east-1".into(),
        start_url: "https://example.awsapps.com/start".into(),
        account_id: "000000000000".into(),
        role_name: "Reader".into(),
    };
    let path = cache_path(&home.0, &sso);
    std::fs::create_dir_all(path.parent().ok_or("cache directory")?)?;
    let env = env(&[]);
    let mut context = context(&env, 1_767_225_700_000)?;
    // Any refresh would reach a closed loopback port and fail.
    use rustls_platform_verifier::BuilderVerifierExt;
    let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_platform_verifier()?
    .with_no_client_auth();
    context.https = reqwest::Client::builder()
        .resolve(
            "oidc.us-east-1.amazonaws.com",
            std::net::SocketAddr::from(([127, 0, 0, 1], 9)),
        )
        .no_proxy()
        .use_preconfigured_tls(tls)
        .build()?;
    let home_dir = Some(home.0.clone());
    for process in [false, true] {
        // Expired, refreshable, and holding a refresh token that must not be spent.
        std::fs::write(
            &path,
            r#"{"accessToken":"stale","expiresAt":"2026-01-01T00:00:00Z","registrationExpiresAt":"2030-01-01T00:00:00Z","clientId":"c","clientSecret":"s","refreshToken":"single-use"}"#,
        )?;
        // Whoever holds the refresh while this request waits on it.
        let held: Box<dyn std::any::Any + Send> = if process {
            // A separate open file description, as another process holds it.
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path.with_extension("json.lock"))?;
            file.try_lock()?;
            Box::new(file)
        } else {
            Box::new(
                RefreshLock::acquire(&path)
                    .await
                    .map_err(|f| format!("{f:?}"))?,
            )
        };
        let (token, renewed) = tokio::join!(sso_token(&context, &home_dir, &sso), async {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let written = std::fs::write(
                &path,
                r#"{"accessToken":"renewed-elsewhere","expiresAt":"2030-01-01T00:00:00Z","registrationExpiresAt":"2030-01-01T00:00:00Z","clientId":"c","clientSecret":"s","refreshToken":"rotated"}"#,
            );
            drop(held);
            written
        });
        renewed?;
        assert_eq!(
            token.map(|token| token.to_string()),
            Ok("renewed-elsewhere".to_owned()),
            "process holder: {process}"
        );
    }
    Ok(())
}

/// With no AWS configuration on a machine without instance metadata, the
/// chain ends unconfigured, promptly, rather than as a busy service.
#[tokio::test]
async fn an_unreachable_metadata_service_is_unconfigured_not_busy() -> TestResult {
    let closed = std::net::TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}", closed.local_addr()?);
    drop(closed);
    let env = env(&[("AWS_EC2_METADATA_SERVICE_ENDPOINT", &endpoint)]);
    let started = tokio::time::Instant::now();
    assert_eq!(
        resolve(&context(&env, 0)?, None).await.err(),
        Some(Failure::Unavailable)
    );
    assert!(
        started.elapsed() < std::time::Duration::from_millis(400),
        "an absent metadata service was retried"
    );
    Ok(())
}

/// Environment keys need neither shared file, so an unreadable one (here a
/// directory) does not stand in their way.
#[tokio::test]
async fn environment_keys_resolve_when_the_shared_files_are_unreadable() -> TestResult {
    let directory = std::env::temp_dir();
    let directory = directory.to_str().ok_or("temp path is not Unicode")?;
    let env = env(&[
        ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE"),
        ("AWS_SECRET_ACCESS_KEY", "synthetic"),
        ("AWS_CONFIG_FILE", directory),
    ]);
    let credentials = crate::aws::cache::resolve(&context(&env, 0)?, None)
        .await
        .map_err(|f| format!("{f:?}"))?;
    assert_eq!(credentials.access_key_id, "AKIDEXAMPLE");
    Ok(())
}

/// A credential reply cut off mid-body is a transport fault, retried and
/// then transient, never a refused credential.
#[tokio::test]
async fn a_reply_cut_off_mid_body_is_transient() -> TestResult {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte).await {
                    Ok(1) => head.push(byte[0]),
                    _ => break,
                }
            }
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4096\r\n\r\n{\"Code\"")
                .await;
        }
    });
    let cut = container_env(&base, "synthetic-auth-cut");
    assert_eq!(
        super::resolve(&context(&cut, 0)?, None).await.err(),
        Some(Failure::Transient)
    );
    Ok(())
}

#[test]
fn windows_rename_retry_covers_sharing_and_lock_violations() {
    assert!(super::sso::is_retryable_windows_rename(
        &std::io::Error::from_raw_os_error(32)
    ));
    assert!(super::sso::is_retryable_windows_rename(
        &std::io::Error::from_raw_os_error(33)
    ));
    assert!(super::sso::is_retryable_windows_rename(
        &std::io::Error::from(std::io::ErrorKind::PermissionDenied)
    ));
    assert!(!super::sso::is_retryable_windows_rename(
        &std::io::Error::from(std::io::ErrorKind::NotFound)
    ));
    assert!(!super::sso::is_retryable_windows_rename(
        &std::io::Error::from_raw_os_error(2)
    ));
}

#[tokio::test]
async fn explicit_profile_environment_or_container_source_never_falls_back_to_imds() -> TestResult {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let imds_endpoint = format!("http://{}", listener.local_addr()?);
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_hits = std::sync::Arc::clone(&hits);
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            server_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\ntoken")
                .await;
        }
    });

    for credential_source in ["Environment", "EcsContainer"] {
        let dir = Home(std::env::temp_dir().join(format!(
            "grapt-aws-no-imds-{}-{credential_source}",
            std::process::id()
        )));
        std::fs::create_dir_all(&dir.0)?;
        let config_path = dir.0.join("config");
        std::fs::write(
            &config_path,
            format!(
                "[default]\nrole_arn = arn:aws:iam::123456789012:role/FixtureRole\ncredential_source = {credential_source}\n"
            ),
        )?;
        let config_str = config_path.to_str().ok_or("config path")?;
        let env = env(&[
            ("AWS_CONFIG_FILE", config_str),
            ("AWS_EC2_METADATA_SERVICE_ENDPOINT", &imds_endpoint),
        ]);
        let outcome = resolve(&context(&env, 0)?, None).await;
        assert_eq!(
            outcome.err(),
            Some(Failure::Unavailable),
            "credential_source={credential_source} did not fail with Unavailable"
        );
    }
    server.abort();
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "explicit Base::Environment / Base::Container profile fell back to ambient IMDS"
    );
    Ok(())
}
