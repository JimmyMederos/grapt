//! Credentials served over HTTP by this machine's agents: the container
//! credentials endpoint and the instance-metadata service. Both answer with
//! live credentials, so each endpoint is pinned before a token is attached.
use super::{probe, read_text, send, Context, Credentials, Failure};
use std::path::Path;
use zeroize::Zeroizing;

pub(super) async fn from_container(context: &Context<'_>) -> Result<Credentials, Failure> {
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
pub(super) fn container_endpoint_allowed(url: &reqwest::Url) -> bool {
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

/// The origin a configured instance-metadata endpoint names. Its replies are
/// credentials and its token travels in every read, so plaintext reaches only
/// the documented IMDS addresses or this machine; anything else needs HTTPS.
/// A path, query, fragment or user information is refused rather than kept.
pub(super) fn metadata_endpoint(configured: &str) -> Result<String, Failure> {
    let url = reqwest::Url::parse(configured).map_err(|_| Failure::Configuration)?;
    let plaintext_allowed = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.octets() == [169, 254, 169, 254],
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback() || ip.segments() == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x254]
        }
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    let scheme_allowed = match url.scheme() {
        "https" => url.host().is_some(),
        "http" => plaintext_allowed,
        _ => false,
    };
    let base_only = matches!(url.path(), "" | "/")
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    if !(scheme_allowed && base_only) {
        return Err(Failure::Configuration);
    }
    Ok(url.origin().ascii_serialization())
}

pub(super) async fn from_instance_metadata(context: &Context<'_>) -> Result<Credentials, Failure> {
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
        (Some(endpoint), _) => metadata_endpoint(endpoint)?,
        (None, Some(mode)) if mode.eq_ignore_ascii_case("ipv6") => "http://[fd00:ec2::254]".into(),
        (None, Some(mode)) if !mode.eq_ignore_ascii_case("ipv4") => {
            return Err(Failure::Configuration)
        }
        (None, _) => "http://169.254.169.254".into(),
    };
    let client = if endpoint.starts_with("https://") {
        &context.https
    } else {
        &context.local
    };
    let request = client
        .put(format!("{endpoint}/latest/api/token"))
        .header("x-aws-ec2-metadata-token-ttl-seconds", "21600")
        .build()
        .map_err(|_| Failure::Unavailable)?;
    let token = Zeroizing::new(probe(client, request).await?);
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
    let expires_at = field("Expiration")
        .and_then(crate::aws::time::parse_rfc3339)
        .ok_or(Failure::Unavailable)?;
    Ok(Credentials::new(access_key_id, secret, Some(token)).expiring(Some(expires_at)))
}
