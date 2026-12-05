//! The ChatGPT sign-in service's bounded HTTPS client.
use super::{SignInClient, SignInError};

pub fn production_client() -> Result<SignInClient, SignInError> {
    bounded_client(true)
}

pub(crate) fn bounded_client(https_only: bool) -> Result<SignInClient, SignInError> {
    crate::https_client::bounded(https_only)
        .map_err(|_| SignInError::Request("the ChatGPT sign-in service"))
}

/// Explicit plaintext issuer fixture, unavailable in ordinary product builds.
#[cfg(feature = "loopback-testkit")]
pub fn loopback_client(issuer: &str) -> Result<SignInClient, SignInError> {
    if issuer.len() > 2048 {
        return Err(SignInError::Malformed("fixture issuer"));
    }
    let url = reqwest::Url::parse(issuer).map_err(|_| SignInError::Malformed("fixture issuer"))?;
    if url.scheme() != "http"
        || !url
            .host_str()
            .and_then(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .ok()
            })
            .is_some_and(|address| address.is_loopback())
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(SignInError::Malformed("fixture issuer"));
    }
    bounded_client(false)
}
