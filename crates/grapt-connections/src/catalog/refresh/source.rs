//! Where the public catalog is fetched from: one bounded, conditional GET.
use std::sync::Arc;
use std::time::Duration;

use rustls_platform_verifier::BuilderVerifierExt;

use super::{BYTE_CAP, SOURCE};
use crate::catalog::CatalogError;

/// What the source answered: the cached catalog still holds, or a new body.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Unchanged,
    Body {
        bytes: Vec<u8>,
        etag: Option<String>,
    },
}

/// A catalog source and the client that reaches it.
#[derive(Debug)]
pub struct Source {
    url: String,
    client: reqwest::Client,
    byte_cap: usize,
}

impl Source {
    /// The public models.dev catalog over verified HTTPS. A catalog of a few
    /// megabytes may take minutes on a slow link, so only a stalled read or
    /// connect ends early. Proxy settings in the environment are honoured, and redirects are
    /// followed only to HTTPS, at most five.
    pub fn public() -> Result<Self, CatalogError> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(10 * 60))
            .redirect(reqwest::redirect::Policy::limited(5))
            .https_only(true)
            .use_preconfigured_tls(tls()?)
            .build()
            .map_err(|error| {
                CatalogError::Client(
                    "the model catalog client is unavailable".to_owned(),
                    Arc::new(error),
                )
            })?;
        Ok(Self {
            url: SOURCE.into(),
            client,
            byte_cap: BYTE_CAP,
        })
    }

    /// A plaintext source on this machine, so tests never reach the network.
    #[cfg(any(test, feature = "loopback-testkit"))]
    pub fn loopback(port: u16, byte_cap: usize) -> Result<Self, CatalogError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .use_preconfigured_tls(tls()?)
            .build()
            .map_err(|error| {
                CatalogError::Client(
                    "the loopback catalog client is unavailable".to_owned(),
                    Arc::new(error),
                )
            })?;
        Ok(Self {
            url: format!("http://127.0.0.1:{port}/api.json"),
            client,
            byte_cap,
        })
    }

    /// Ask for the catalog, conditionally on `etag`.
    pub async fn fetch(&self, etag: Option<&str>) -> Result<Answer, CatalogError> {
        let mut request = self
            .client
            .get(&self.url)
            .header("user-agent", concat!("grapt/", env!("CARGO_PKG_VERSION")));
        if let Some(tag) = etag {
            request = request.header("if-none-match", tag);
        }
        let mut response = request.send().await.map_err(|error| {
            let cause = Arc::new(error);
            if cause.is_builder() {
                CatalogError::Invalid("models.dev could not be reached".into(), cause)
            } else {
                CatalogError::Fetch("models.dev could not be reached".into(), cause)
            }
        })?;
        match response.status().as_u16() {
            304 => return Ok(Answer::Unchanged),
            200 => (),
            status => {
                return Err(CatalogError::Refused(format!(
                    "models.dev answered HTTP {status}"
                )));
            }
        }
        let etag = response
            .headers()
            .get("etag")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            CatalogError::Fetch("models.dev stopped answering".into(), Arc::new(error))
        })? {
            if chunk.len() > self.byte_cap.saturating_sub(bytes.len()) {
                return Err(CatalogError::Refused(
                    "models.dev catalog exceeds its byte bound".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Answer::Body { bytes, etag })
    }
}

/// Platform-verified TLS on the process's own crypto provider.
fn tls() -> Result<rustls::ClientConfig, CatalogError> {
    let unavailable = |error| {
        CatalogError::Client(
            "the model catalog client is unavailable".to_owned(),
            Arc::new(error),
        )
    };
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(unavailable)?
        .with_platform_verifier()
        .map_err(unavailable)?
        .with_no_client_auth())
}

#[cfg(test)]
mod tests;
