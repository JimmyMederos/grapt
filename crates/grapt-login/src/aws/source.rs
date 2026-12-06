//! Where AWS credentials come from: the environment, the shared profile files
//! (static keys, assumed roles, web identity, IAM Identity Center), container
//! credentials, and EC2 instance metadata.
//!
//! Nothing is cached between calls, so rotated files, environment and SSO
//! tokens are observed on the next request.
use super::profile::{Base, Chain, ChainError, Profiles, Role, Sso};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroize::Zeroizing;

const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const SSO_REFRESH_WINDOW_SECONDS: i64 = 5 * 60;

pub(crate) struct Credentials {
    pub(crate) access_key_id: String,
    pub(crate) secret_access_key: Zeroizing<String>,
    pub(crate) session_token: Option<Zeroizing<String>>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials").finish_non_exhaustive()
    }
}

impl Credentials {
    pub(crate) fn key(&self) -> super::sigv4::Key<'_> {
        super::sigv4::Key {
            access_key_id: &self.access_key_id,
            secret_access_key: &self.secret_access_key,
            session_token: self.session_token.as_ref().map(|token| token.as_str()),
        }
    }

    fn new(access_key_id: &str, secret_access_key: &str, session_token: Option<&str>) -> Self {
        Self {
            access_key_id: access_key_id.to_owned(),
            secret_access_key: Zeroizing::new(secret_access_key.to_owned()),
            session_token: session_token.map(|token| Zeroizing::new(token.to_owned())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    /// This source is not configured; the default chain tries the next one.
    NotLoaded,
    /// Configured in a way that cannot be used; the chain stops.
    Configuration,
    /// Configured, but the credentials could not be obtained; the chain stops.
    Unavailable,
}

const VARIABLES: [&str; 20] = [
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_PROFILE",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_ROLE_ARN",
    "AWS_ROLE_SESSION_NAME",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
    "AWS_EC2_METADATA_DISABLED",
    "AWS_EC2_METADATA_SERVICE_ENDPOINT",
    "AWS_EC2_METADATA_SERVICE_ENDPOINT_MODE",
    "HOME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
];

/// The AWS-relevant environment, captured once per resolution.
#[derive(Debug, Default)]
pub(crate) struct Env {
    /// `None` marks a variable that is set but not Unicode.
    values: BTreeMap<&'static str, Option<String>>,
}

impl Env {
    pub(crate) fn from_process() -> Self {
        let mut values = BTreeMap::new();
        for name in VARIABLES {
            if let Some(value) = std::env::var_os(name) {
                values.insert(name, value.into_string().ok());
            }
        }
        Self { values }
    }

    /// An unset or blank variable is absent; a non-Unicode one is unusable.
    fn get(&self, name: &str) -> Result<Option<&str>, Failure> {
        match self.values.get(name) {
            None => Ok(None),
            Some(None) => Err(Failure::Configuration),
            Some(Some(value)) if value.trim().is_empty() => Ok(None),
            Some(Some(value)) => Ok(Some(value)),
        }
    }

    fn home(&self) -> Result<Option<PathBuf>, Failure> {
        if let Some(home) = self.get("HOME")? {
            return Ok(Some(PathBuf::from(home)));
        }
        if cfg!(windows) {
            if let Some(profile) = self.get("USERPROFILE")? {
                return Ok(Some(PathBuf::from(profile)));
            }
            if let (Some(drive), Some(path)) = (self.get("HOMEDRIVE")?, self.get("HOMEPATH")?) {
                return Ok(Some(PathBuf::from(format!("{drive}{path}"))));
            }
        }
        Ok(None)
    }
}

/// Everything one resolution needs: the signing region, the clock reading and
/// two bounded clients (TLS-only for AWS APIs, plaintext for link-local services).
pub(crate) struct Context<'a> {
    pub(crate) env: &'a Env,
    pub(crate) region: &'a str,
    pub(crate) now_millis: i64,
    pub(crate) https: reqwest::Client,
    pub(crate) local: reqwest::Client,
}

impl Context<'_> {
    fn now_seconds(&self) -> i64 {
        self.now_millis.div_euclid(1_000)
    }
}

/// An explicit profile never falls back to ambient credentials.
pub(crate) async fn resolve(
    context: &Context<'_>,
    profile: Option<&str>,
) -> Result<Credentials, Failure> {
    if let Some(profile) = profile {
        return match from_profile(context, profile).await {
            Err(Failure::NotLoaded) => Err(Failure::Unavailable),
            other => other,
        };
    }
    let selected = context
        .env
        .get("AWS_PROFILE")?
        .unwrap_or("default")
        .to_owned();
    let environment = from_environment(context.env);
    if !matches!(environment, Err(Failure::NotLoaded)) {
        return environment;
    }
    let profile = from_profile(context, &selected).await;
    if !matches!(profile, Err(Failure::NotLoaded)) {
        return profile;
    }
    let web_identity = from_web_identity_environment(context).await;
    if !matches!(web_identity, Err(Failure::NotLoaded)) {
        return web_identity;
    }
    let container = from_container(context).await;
    if !matches!(container, Err(Failure::NotLoaded)) {
        return container;
    }
    match from_instance_metadata(context).await {
        Err(Failure::NotLoaded) => Err(Failure::Unavailable),
        other => other,
    }
}

fn from_environment(env: &Env) -> Result<Credentials, Failure> {
    match (
        env.get("AWS_ACCESS_KEY_ID")?,
        env.get("AWS_SECRET_ACCESS_KEY")?,
    ) {
        (Some(access_key_id), Some(secret)) => Ok(Credentials::new(
            access_key_id,
            secret,
            env.get("AWS_SESSION_TOKEN")?,
        )),
        _ => Err(Failure::NotLoaded),
    }
}

async fn from_profile(context: &Context<'_>, selected: &str) -> Result<Credentials, Failure> {
    let home = context.env.home()?;
    let config = shared_file(context.env, &home, "AWS_CONFIG_FILE", "config").await?;
    let credentials = shared_file(
        context.env,
        &home,
        "AWS_SHARED_CREDENTIALS_FILE",
        "credentials",
    )
    .await?;
    let chain = Profiles::parse(&config, &credentials)
        .and_then(|profiles| profiles.chain(selected))
        .map_err(|error| match error {
            ChainError::NotConfigured => Failure::NotLoaded,
            ChainError::Invalid => Failure::Configuration,
        })?;
    let Chain { base, roles } = chain;
    let mut credentials = match base {
        Base::Environment => from_environment(context.env)?,
        Base::InstanceMetadata => from_instance_metadata(context).await?,
        Base::Container => from_container(context).await?,
        Base::Static(key) => Credentials::new(
            &key.access_key_id,
            &key.secret_access_key,
            key.session_token.as_deref(),
        ),
        Base::WebIdentity {
            role_arn,
            token_file,
            session_name,
        } => {
            let session = session_name
                .unwrap_or_else(|| format!("web-identity-token-profile-{}", context.now_millis));
            web_identity(context, &role_arn, Path::new(&token_file), &session).await?
        }
        Base::Sso(sso) => from_sso(context, &home, &sso).await?,
    };
    for role in &roles {
        credentials = assume_role(context, &credentials, role).await?;
    }
    Ok(credentials)
}

/// The override variable when set, else `~/.aws/<name>`. An absent file is
/// empty; a present file that cannot be read is a configuration fault.
async fn shared_file(
    env: &Env,
    home: &Option<PathBuf>,
    variable: &str,
    name: &str,
) -> Result<String, Failure> {
    let path = match env.get(variable)? {
        Some(path) => match (path.strip_prefix("~/").or(path.strip_prefix("~\\")), home) {
            (Some(rest), Some(home)) => home.join(rest),
            (Some(_), None) => return Err(Failure::Configuration),
            (None, _) => PathBuf::from(path),
        },
        None => match home {
            Some(home) => home.join(".aws").join(name),
            None => return Ok(String::new()),
        },
    };
    match read_text(&path).await {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(_) => Err(Failure::Configuration),
    }
}

/// Read at most [`MAX_FILE_BYTES`] from the opened file itself, so a file that
/// grows after any size check cannot make the read unbounded.
async fn read_text(path: &Path) -> std::io::Result<String> {
    let file = tokio::fs::File::open(path).await?;
    let mut bytes = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(
        &mut tokio::io::AsyncReadExt::take(file, MAX_FILE_BYTES + 1),
        &mut bytes,
    )
    .await?;
    if u64::try_from(bytes.len()).map_or(true, |length| length > MAX_FILE_BYTES) {
        return Err(std::io::Error::other("file exceeds the read bound"));
    }
    String::from_utf8(bytes)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "not UTF-8"))
}

/// An AWS region is one DNS label of lowercase letters, digits and inner
/// hyphens. Checked before a region names any host a credential is sent to.
pub(crate) fn valid_region(region: &str) -> bool {
    !region.is_empty()
        && region.len() <= 63
        && !region.starts_with('-')
        && !region.ends_with('-')
        && region
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn partition_domain(region: &str) -> &'static str {
    if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    }
}

async fn from_web_identity_environment(context: &Context<'_>) -> Result<Credentials, Failure> {
    let env = context.env;
    let (Some(token_file), Some(role_arn)) = (
        env.get("AWS_WEB_IDENTITY_TOKEN_FILE")?,
        env.get("AWS_ROLE_ARN")?,
    ) else {
        return Err(Failure::NotLoaded);
    };
    let session = match env.get("AWS_ROLE_SESSION_NAME")? {
        Some(session) => session.to_owned(),
        None => format!("web-identity-token-{}", context.now_millis),
    };
    web_identity(context, role_arn, Path::new(token_file), &session).await
}

async fn web_identity(
    context: &Context<'_>,
    role_arn: &str,
    token_file: &Path,
    session: &str,
) -> Result<Credentials, Failure> {
    let token = Zeroizing::new(
        read_text(token_file)
            .await
            .map_err(|_| Failure::Unavailable)?
            .trim()
            .to_owned(),
    );
    let form = [
        ("Action", "AssumeRoleWithWebIdentity"),
        ("RoleArn", role_arn),
        ("RoleSessionName", session),
        ("Version", "2011-06-15"),
        ("WebIdentityToken", token.as_str()),
    ];
    sts(context, &form, None).await
}

async fn assume_role(
    context: &Context<'_>,
    source: &Credentials,
    role: &Role,
) -> Result<Credentials, Failure> {
    let session = role
        .session_name
        .clone()
        .unwrap_or_else(|| format!("assume-role-from-profile-{}", context.now_millis));
    let mut form = vec![
        ("Action", "AssumeRole"),
        ("RoleArn", role.arn.as_str()),
        ("RoleSessionName", session.as_str()),
        ("Version", "2011-06-15"),
    ];
    if let Some(external_id) = &role.external_id {
        form.push(("ExternalId", external_id));
    }
    sts(context, &form, Some(source)).await
}

/// One STS query-protocol call against the regional endpoint.
async fn sts(
    context: &Context<'_>,
    form: &[(&str, &str)],
    signer: Option<&Credentials>,
) -> Result<Credentials, Failure> {
    let body = Zeroizing::new(
        form.iter()
            .map(|(name, value)| format!("{name}={}", super::sigv4::encode(value, false)))
            .collect::<Vec<_>>()
            .join("&"),
    );
    let url = format!(
        "https://sts.{}.{}/",
        context.region,
        partition_domain(context.region)
    );
    let mut request = context
        .https
        .post(url)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body.as_bytes().to_vec())
        .build()
        .map_err(|_| Failure::Unavailable)?;
    if let Some(signer) = signer {
        request = super::sign_request(request, signer, context.region, "sts", context.now_millis)
            .map_err(|_| Failure::Unavailable)?;
    }
    let text = Zeroizing::new(send(&context.https, request).await?);
    sts_credentials(&text)
}

/// The `<Credentials>` block of an AssumeRole* response.
fn sts_credentials(text: &str) -> Result<Credentials, Failure> {
    let block = xml_element(text, "Credentials").ok_or(Failure::Unavailable)?;
    let field = |name| {
        xml_element(block, name)
            .map(xml_unescape)
            .map(Zeroizing::new)
            .filter(|value| !value.is_empty())
    };
    match (
        field("AccessKeyId"),
        field("SecretAccessKey"),
        field("SessionToken"),
    ) {
        (Some(access_key_id), Some(secret), Some(token)) => {
            Ok(Credentials::new(&access_key_id, &secret, Some(&token)))
        }
        _ => Err(Failure::Unavailable),
    }
}

/// Send, require a 2xx and read a bounded UTF-8 body.
async fn send(client: &reqwest::Client, request: reqwest::Request) -> Result<String, Failure> {
    let mut response = client
        .execute(request)
        .await
        .map_err(|_| Failure::Unavailable)?;
    if !response.status().is_success() {
        return Err(Failure::Unavailable);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Unavailable)? {
        if chunk.len() > MAX_RESPONSE_BYTES.saturating_sub(body.len()) {
            return Err(Failure::Unavailable);
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|_| Failure::Unavailable)
}

/// The text inside the first `<name>...</name>`.
fn xml_element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let rest = xml.get(start..)?;
    rest.get(..rest.find(&close)?)
}

fn xml_unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#xD;", "\r")
        .replace("&#xA;", "\n")
        .replace("&amp;", "&")
}

async fn from_sso(
    context: &Context<'_>,
    home: &Option<PathBuf>,
    sso: &Sso,
) -> Result<Credentials, Failure> {
    if !valid_region(&sso.region) {
        return Err(Failure::Configuration);
    }
    let token = sso_token(context, home, sso).await?;
    let mut url = reqwest::Url::parse(&format!(
        "https://portal.sso.{}.{}/federation/credentials",
        sso.region,
        partition_domain(&sso.region)
    ))
    .map_err(|_| Failure::Configuration)?;
    url.query_pairs_mut()
        .append_pair("account_id", &sso.account_id)
        .append_pair("role_name", &sso.role_name);
    let request = context
        .https
        .get(url)
        .header("x-amz-sso_bearer_token", token.as_str())
        .build()
        .map_err(|_| Failure::Unavailable)?;
    let text = Zeroizing::new(send(&context.https, request).await?);
    role_credentials(&text)
}

/// The `roleCredentials` object of a GetRoleCredentials response.
fn role_credentials(text: &str) -> Result<Credentials, Failure> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|_| Failure::Unavailable)?;
    let role = &value["roleCredentials"];
    let field = |name: &str| role[name].as_str().filter(|value| !value.is_empty());
    match (
        field("accessKeyId"),
        field("secretAccessKey"),
        field("sessionToken"),
    ) {
        (Some(access_key_id), Some(secret), Some(token)) => {
            Ok(Credentials::new(access_key_id, secret, Some(token)))
        }
        _ => Err(Failure::Unavailable),
    }
}

/// The cached IAM Identity Center access token, refreshed in place when an
/// `sso-session` token is within five minutes of expiry. A token that is
/// expired and cannot be refreshed asks the user to sign in again.
async fn sso_token(
    context: &Context<'_>,
    home: &Option<PathBuf>,
    sso: &Sso,
) -> Result<Zeroizing<String>, Failure> {
    let home = home.as_ref().ok_or(Failure::Unavailable)?;
    let identity = sso.session_name.as_deref().unwrap_or(&sso.start_url);
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, identity.as_bytes());
    let path = home
        .join(".aws")
        .join("sso")
        .join("cache")
        .join(format!("{}.json", super::sigv4::hex(digest.as_ref())));
    let text = Zeroizing::new(read_text(&path).await.map_err(|_| Failure::Unavailable)?);
    let mut cached: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&text).map_err(|_| Failure::Unavailable)?;
    let text_field = |cached: &serde_json::Map<String, serde_json::Value>, name: &str| {
        cached
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    let access_token = text_field(&cached, "accessToken").ok_or(Failure::Unavailable)?;
    let expires_at = text_field(&cached, "expiresAt")
        .and_then(|stamp| super::time::parse_rfc3339(&stamp))
        .ok_or(Failure::Unavailable)?;
    let now = context.now_seconds();
    let expired = expires_at <= now;
    let refreshable = sso.session_name.is_some()
        && text_field(&cached, "registrationExpiresAt")
            .and_then(|stamp| super::time::parse_rfc3339(&stamp))
            .is_some_and(|registration| registration > now);
    if expires_at - SSO_REFRESH_WINDOW_SECONDS > now || !refreshable {
        return if expired {
            Err(Failure::Unavailable)
        } else {
            Ok(Zeroizing::new(access_token))
        };
    }
    match refresh_sso_token(context, sso, &mut cached).await {
        Ok(token) => {
            // The refreshed token is already usable; a failed cache write only
            // means the next request refreshes again.
            let _ = write_sso_cache(&path, &cached).await;
            Ok(token)
        }
        Err(_) if !expired => Ok(Zeroizing::new(access_token)),
        Err(error) => Err(error),
    }
}

async fn refresh_sso_token(
    context: &Context<'_>,
    sso: &Sso,
    cached: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<Zeroizing<String>, Failure> {
    let field = |name: &str| {
        cached
            .get(name)
            .and_then(serde_json::Value::as_str)
            .ok_or(Failure::Unavailable)
    };
    let body = Zeroizing::new(
        serde_json::json!({
            "clientId": field("clientId")?,
            "clientSecret": field("clientSecret")?,
            "grantType": "refresh_token",
            "refreshToken": field("refreshToken")?,
        })
        .to_string(),
    );
    let request = context
        .https
        .post(format!(
            "https://oidc.{}.{}/token",
            sso.region,
            partition_domain(&sso.region)
        ))
        .header("content-type", "application/json")
        .body(body.as_bytes().to_vec())
        .build()
        .map_err(|_| Failure::Unavailable)?;
    let text = Zeroizing::new(send(&context.https, request).await?);
    let reply: serde_json::Value = serde_json::from_str(&text).map_err(|_| Failure::Unavailable)?;
    let access_token = reply["accessToken"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or(Failure::Unavailable)?;
    let expires_in = reply["expiresIn"]
        .as_i64()
        .filter(|seconds| *seconds > 0)
        .ok_or(Failure::Unavailable)?;
    let expires_at = context.now_seconds().saturating_add(expires_in);
    let (year, month, day) = super::time::civil_from_days(expires_at.div_euclid(86_400));
    let second = expires_at.rem_euclid(86_400);
    let stamp = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        second / 3_600,
        second % 3_600 / 60,
        second % 60
    );
    cached.insert("accessToken".into(), access_token.into());
    cached.insert("expiresAt".into(), stamp.into());
    if let Some(refresh) = reply["refreshToken"]
        .as_str()
        .filter(|token| !token.is_empty())
    {
        cached.insert("refreshToken".into(), refresh.into());
    }
    Ok(Zeroizing::new(access_token.to_owned()))
}

/// Replace the cache file atomically, owner-only where the platform allows.
async fn write_sso_cache(
    path: &Path,
    cached: &serde_json::Map<String, serde_json::Value>,
) -> std::io::Result<()> {
    static STAGING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let bytes = Zeroizing::new(serde_json::to_vec(cached).map_err(std::io::Error::other)?);
    if u64::try_from(bytes.len()).map_or(true, |length| length > MAX_FILE_BYTES) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "SSO cache exceeds the read bound",
        ));
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    // Each writer stages under its own name, and only a file this writer
    // created is ever removed, so concurrent refreshes cannot unlink each other.
    let mut attempt = 0;
    let (temporary, mut file) = loop {
        let sequence = STAGING.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temporary = path.with_extension(format!("json.{}.{sequence}.tmp", std::process::id()));
        match options.open(&temporary).await {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempt < 8 => {
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    };
    let written = async {
        tokio::io::AsyncWriteExt::write_all(&mut file, &bytes).await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&temporary, path).await
    }
    .await;
    if written.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    written
}

async fn from_container(context: &Context<'_>) -> Result<Credentials, Failure> {
    let env = context.env;
    let url = if let Some(relative) = env.get("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI")? {
        container_relative_url(relative)?
    } else if let Some(full) = env.get("AWS_CONTAINER_CREDENTIALS_FULL_URI")? {
        let parsed = reqwest::Url::parse(full).map_err(|_| Failure::Configuration)?;
        if !container_endpoint_allowed(&parsed) {
            return Err(Failure::Configuration);
        }
        full.to_owned()
    } else {
        return Err(Failure::NotLoaded);
    };
    let token = match env.get("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE")? {
        Some(file) => Some(Zeroizing::new(
            read_text(Path::new(file))
                .await
                .map_err(|_| Failure::Unavailable)?
                .trim()
                .to_owned(),
        )),
        None => env
            .get("AWS_CONTAINER_AUTHORIZATION_TOKEN")?
            .map(|token| Zeroizing::new(token.to_owned())),
    };
    let client = if url.starts_with("https://") {
        &context.https
    } else {
        &context.local
    };
    let mut request = client.get(url);
    if let Some(token) = &token {
        request = request.header("authorization", token.as_str());
    }
    let request = request.build().map_err(|_| Failure::Unavailable)?;
    let text = Zeroizing::new(send(client, request).await?);
    json_credentials(&text)
}

/// The ECS agent URL for a relative path. The path is checked before it is
/// joined and the result again after, so no spelling (`//host`, `@host`, a
/// backslash) can move the authority off the agent before a token is attached.
fn container_relative_url(relative: &str) -> Result<String, Failure> {
    const AGENT: &str = "http://169.254.170.2";
    let well_formed = relative.starts_with('/')
        && !relative.starts_with("//")
        && !relative.contains(['@', '\\', '#'])
        && !relative
            .chars()
            .any(|character| character.is_control() || character == ' ');
    if !well_formed {
        return Err(Failure::Configuration);
    }
    let url = format!("{AGENT}{relative}");
    let parsed = reqwest::Url::parse(&url).map_err(|_| Failure::Configuration)?;
    let pinned = parsed.scheme() == "http"
        && parsed.host() == Some(url::Host::Ipv4(std::net::Ipv4Addr::new(169, 254, 170, 2)))
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none();
    if !pinned {
        return Err(Failure::Configuration);
    }
    Ok(url)
}

/// HTTPS anywhere; plaintext only to loopback or the documented ECS/EKS agents.
fn container_endpoint_allowed(url: &reqwest::Url) -> bool {
    match (url.scheme(), url.host()) {
        ("https", Some(_)) => true,
        ("http", Some(url::Host::Domain(domain))) => domain.eq_ignore_ascii_case("localhost"),
        ("http", Some(url::Host::Ipv4(ip))) => {
            ip.is_loopback()
                || ip.octets() == [169, 254, 170, 2]
                || ip.octets() == [169, 254, 170, 23]
        }
        ("http", Some(url::Host::Ipv6(ip))) => {
            ip.is_loopback() || ip.segments() == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x23]
        }
        _ => false,
    }
}

async fn from_instance_metadata(context: &Context<'_>) -> Result<Credentials, Failure> {
    let env = context.env;
    if env
        .get("AWS_EC2_METADATA_DISABLED")?
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
    {
        return Err(Failure::NotLoaded);
    }
    let endpoint = match (
        env.get("AWS_EC2_METADATA_SERVICE_ENDPOINT")?,
        env.get("AWS_EC2_METADATA_SERVICE_ENDPOINT_MODE")?,
    ) {
        (Some(endpoint), _) => endpoint.trim_end_matches('/').to_owned(),
        (None, Some(mode)) if mode.eq_ignore_ascii_case("ipv6") => "http://[fd00:ec2::254]".into(),
        (None, Some(mode)) if !mode.eq_ignore_ascii_case("ipv4") => {
            return Err(Failure::Configuration)
        }
        (None, _) => "http://169.254.169.254".into(),
    };
    let client = &context.local;
    let request = client
        .put(format!("{endpoint}/latest/api/token"))
        .header("x-aws-ec2-metadata-token-ttl-seconds", "21600")
        .build()
        .map_err(|_| Failure::Unavailable)?;
    let token = Zeroizing::new(send(client, request).await?);
    let get = |path: String| {
        client
            .get(format!("{endpoint}{path}"))
            .header("x-aws-ec2-metadata-token", token.as_str())
            .build()
            .map_err(|_| Failure::Unavailable)
    };
    let roles = send(
        client,
        get("/latest/meta-data/iam/security-credentials/".into())?,
    )
    .await?;
    let role = roles
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or(Failure::NotLoaded)?;
    // IAM role names are drawn from this set; anything else is not a role.
    if !role
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"+=,.@-_".contains(&byte))
    {
        return Err(Failure::Unavailable);
    }
    let text = Zeroizing::new(
        send(
            client,
            get(format!("/latest/meta-data/iam/security-credentials/{role}"))?,
        )
        .await?,
    );
    json_credentials(&text)
}

/// The container and instance-metadata credential document.
fn json_credentials(text: &str) -> Result<Credentials, Failure> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|_| Failure::Unavailable)?;
    if value
        .get("Code")
        .is_some_and(|code| code.as_str() != Some("Success"))
    {
        return Err(Failure::Unavailable);
    }
    let field = |name: &str| value[name].as_str().filter(|value| !value.is_empty());
    let access_key_id = field("AccessKeyId").ok_or(Failure::Unavailable)?;
    let secret = field("SecretAccessKey").ok_or(Failure::Unavailable)?;
    let token = field("Token").ok_or(Failure::Unavailable)?;
    field("Expiration")
        .and_then(super::time::parse_rfc3339)
        .ok_or(Failure::Unavailable)?;
    Ok(Credentials::new(access_key_id, secret, Some(token)))
}

/// Bounded plaintext client for link-local credential services: a short
/// connect timeout so hosts without them fail fast.
pub(crate) fn local_client() -> Result<reqwest::Client, Failure> {
    crate::https_client::bounded_with(false, Duration::from_secs(1), Duration::from_secs(5))
        .map_err(|_| Failure::Unavailable)
}

#[cfg(test)]
#[path = "source_tests.rs"]
mod tests;
