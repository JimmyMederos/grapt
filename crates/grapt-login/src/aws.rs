//! Explicit AWS credential-chain selection and Bedrock request signing.
use grapt_types::ClockAuthority;
use serde::{Deserialize, Serialize};
use std::time::Duration;

mod cache;
mod profile;
mod sigv4;
mod source;
mod time;

/// Persist the selection, never the rotating credentials resolved from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    region: String,
    profile: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum AwsError {
    #[error("invalid AWS region or profile")]
    Invalid,
    #[error("AWS credentials are unavailable; configure the selected AWS profile or credential chain and retry")]
    Unavailable,
    #[error("the AWS credential service did not answer or is busy; retry shortly")]
    Transient,
    #[error("AWS profile configuration could not be used; credential_process is unsupported; use environment credentials, a shared static profile, SSO, web identity or an IAM role")]
    ProfileConfiguration,
    #[error("AWS request signing failed; check the AWS credentials and system clock, then retry")]
    Signing,
}

impl Selection {
    pub fn new(region: String, profile: Option<String>) -> Result<Self, AwsError> {
        let selection = Self { region, profile };
        if !selection.valid() {
            return Err(AwsError::Invalid);
        }
        Ok(selection)
    }

    pub(crate) fn valid(&self) -> bool {
        !self.region.is_empty()
            && self.region.len() <= 64
            && !self.region.starts_with('-')
            && !self.region.ends_with('-')
            && !self.region.contains("--")
            && self
                .region
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && self.profile.as_ref().is_none_or(|profile| {
                !profile.is_empty()
                    && profile.len() <= 256
                    && !profile.chars().any(char::is_control)
            })
    }

    /// Temporary credentials are reused until shortly before they expire, and
    /// any change to the AWS environment or shared files resolves afresh.
    /// Profiles requiring credential_process refuse without starting a helper.
    pub async fn sign(
        &self,
        request: reqwest::Request,
        clock: &(dyn ClockAuthority + Sync),
    ) -> Result<reqwest::Request, AwsError> {
        if !self.valid() {
            return Err(AwsError::Invalid);
        }
        let now_millis = clock.now().as_millis();
        let env = source::Env::from_process();
        let context = source::Context {
            env: &env,
            region: &self.region,
            now_millis,
            https: crate::https_client::bounded(true).map_err(|_| AwsError::Unavailable)?,
            local: source::local_client().map_err(|_| AwsError::Unavailable)?,
        };
        let credentials = tokio::time::timeout(
            Duration::from_secs(15),
            cache::resolve(&context, self.profile.as_deref()),
        )
        .await
        .map_err(|_| AwsError::Transient)?
        .map_err(|failure| match failure {
            source::Failure::Configuration => AwsError::ProfileConfiguration,
            source::Failure::NotLoaded | source::Failure::Unavailable => AwsError::Unavailable,
            source::Failure::Transient => AwsError::Transient,
        })?;
        sign_request(request, &credentials, &self.region, "bedrock", now_millis)
    }
}

/// Sign a buffered request in place for `service`, replacing any stale signature.
pub(crate) fn sign_request(
    mut request: reqwest::Request,
    credentials: &source::Credentials,
    region: &str,
    service: &str,
    now_millis: i64,
) -> Result<reqwest::Request, AwsError> {
    for name in [
        "authorization",
        "x-amz-date",
        "x-amz-security-token",
        "x-amz-content-sha256",
    ] {
        request.headers_mut().remove(name);
    }
    let body = request
        .body()
        .map_or(Some(&[][..]), reqwest::Body::as_bytes)
        .ok_or(AwsError::Signing)?;
    let headers = request
        .headers()
        .iter()
        .map(|(name, value)| {
            value
                .to_str()
                .map(|value| (name.as_str(), value))
                .map_err(|_| AwsError::Signing)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let url = request.url();
    let host = url.host_str().ok_or(AwsError::Signing)?;
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let signature = sigv4::sign(
        credentials.key(),
        sigv4::Scope {
            region,
            service,
            unix_seconds: now_millis.div_euclid(1_000),
        },
        sigv4::Message {
            method: request.method().as_str(),
            authority: &authority,
            path: url.path(),
            query: url.query(),
            headers: &headers,
            body,
        },
        sigv4::Options {
            normalize_path: true,
            content_sha256_header: false,
        },
    );
    for (name, value) in signature {
        let mut value =
            reqwest::header::HeaderValue::from_str(&value).map_err(|_| AwsError::Signing)?;
        value.set_sensitive(true);
        request.headers_mut().insert(name, value);
    }
    Ok(request)
}
