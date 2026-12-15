//! Where AWS credentials come from: the environment, the shared profile files
//! (static keys, assumed roles, web identity, IAM Identity Center), container
//! credentials, and EC2 instance metadata.
//!
//! Resolution itself caches nothing; [`super::cache`] keeps expiring
//! credentials per selection, keyed so rotated files and environment are
//! observed on the next request.
use super::profile::{Base, Chain, ChainError, Profiles, Role};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroize::Zeroizing;

const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Attempts at one credential-service call before a transient fault stands.
const SEND_ATTEMPTS: u32 = 3;

#[derive(Clone)]
pub(crate) struct Credentials {
    pub(crate) access_key_id: String,
    pub(crate) secret_access_key: Zeroizing<String>,
    pub(crate) session_token: Option<Zeroizing<String>>,
    /// When temporary credentials expire, in Unix seconds; `None` for keys
    /// that do not expire on their own and are never cached.
    pub(crate) expires_at: Option<i64>,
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
            expires_at: None,
        }
    }

    fn expiring(mut self, expires_at: Option<i64>) -> Self {
        self.expires_at = expires_at;
        self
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
    /// The credential service did not answer, or answered that it is busy or
    /// failing (429, 5xx), through every attempt; a later request may succeed.
    Transient,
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

/// A digest of everything resolution reads besides the services it calls:
/// each AWS variable (set, unset or not Unicode) and both shared files.
pub(crate) async fn inputs_digest(context: &Context<'_>) -> Result<[u8; 32], Failure> {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    for name in VARIABLES {
        let value = context.env.values.get(name);
        let (tag, bytes): (&[u8], &[u8]) = match value {
            None => (b"unset", b""),
            Some(None) => (b"opaque", b""),
            Some(Some(value)) => (b"value", value.as_bytes()),
        };
        for part in [name.as_bytes(), tag, bytes] {
            digest.update(&(part.len() as u64).to_le_bytes());
            digest.update(part);
        }
    }
    let home = context.env.home()?;
    for (variable, name) in [
        ("AWS_CONFIG_FILE", "config"),
        ("AWS_SHARED_CREDENTIALS_FILE", "credentials"),
    ] {
        let text = Zeroizing::new(shared_file(context.env, &home, variable, name).await?);
        digest.update(&(text.len() as u64).to_le_bytes());
        digest.update(text.as_bytes());
    }
    let mut inputs = [0; 32];
    inputs.copy_from_slice(digest.finish().as_ref());
    Ok(inputs)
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
        // Named by the profile, so an absent source is unavailable, never
        // unconfigured (which would let the default chain fall back to IMDS).
        Base::Environment => match from_environment(context.env) {
            Err(Failure::NotLoaded) => return Err(Failure::Unavailable),
            other => other?,
        },
        Base::InstanceMetadata => match from_instance_metadata(context).await {
            Err(Failure::NotLoaded) => return Err(Failure::Unavailable),
            other => other?,
        },
        Base::Container => match from_container(context).await {
            Err(Failure::NotLoaded) => return Err(Failure::Unavailable),
            other => other?,
        },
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
            let expires_at = xml_element(block, "Expiration").and_then(super::time::parse_rfc3339);
            Ok(Credentials::new(&access_key_id, &secret, Some(&token)).expiring(expires_at))
        }
        _ => Err(Failure::Unavailable),
    }
}

/// Send, require a 2xx and read a bounded UTF-8 body. A transport failure,
/// 429 or 5xx is retried with a short backoff; if every attempt meets one,
/// the failure is [`Failure::Transient`], so a later request may succeed.
async fn send(client: &reqwest::Client, request: reqwest::Request) -> Result<String, Failure> {
    send_with(client, request, Failure::Transient).await
}

/// [`send`] for the first call to an ambient metadata service the user never
/// configured: a connection that cannot be made means no service is there,
/// so the chain ends as unconfigured instead of busy, without retrying.
/// Once connected, the service's faults are transient as for any other.
async fn probe(client: &reqwest::Client, request: reqwest::Request) -> Result<String, Failure> {
    send_with(client, request, Failure::NotLoaded).await
}

async fn send_with(
    client: &reqwest::Client,
    request: reqwest::Request,
    unreachable: Failure,
) -> Result<String, Failure> {
    let mut attempt = 1;
    loop {
        let retry = request.try_clone().ok_or(Failure::Unavailable)?;
        match send_once(client, retry, unreachable).await {
            Err(Failure::Transient) if attempt < SEND_ATTEMPTS => {
                tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
                attempt += 1;
            }
            other => return other,
        }
    }
}

async fn send_once(
    client: &reqwest::Client,
    request: reqwest::Request,
    unreachable: Failure,
) -> Result<String, Failure> {
    let mut response = client.execute(request).await.map_err(|error| {
        if error.is_connect() {
            unreachable
        } else {
            Failure::Transient
        }
    })?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return Err(Failure::Transient);
    }
    if !status.is_success() {
        return Err(Failure::Unavailable);
    }
    let mut body = Vec::new();
    // A connection dropped or stalled mid-body is a transport fault.
    while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Transient)? {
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

/// Bounded plaintext client for link-local credential services: a short
/// connect timeout so hosts without them fail fast.
pub(crate) fn local_client() -> Result<reqwest::Client, Failure> {
    crate::https_client::bounded_with(false, Duration::from_secs(1), Duration::from_secs(5))
        .map_err(|_| Failure::Unavailable)
}

mod served;
use served::{from_container, from_instance_metadata};
mod sso;
use sso::from_sso;
#[cfg(test)]
use sso::{cache_path, role_credentials, sso_token, write_sso_cache, RefreshLock};

#[cfg(test)]
#[path = "source_tests.rs"]
mod tests;
