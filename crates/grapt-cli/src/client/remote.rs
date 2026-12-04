//! A service on another machine, reached over HTTPS (`grapt run --remote`).
//!
//! This is the only module in this crate's source that names an HTTP client
//! or TLS crate; every other API request goes to a service on this machine
//! or in this process. (ChatGPT sign-in uses grapt-login's own client.) The
//! test below keeps it that way.
use std::sync::Arc;
use std::time::Duration;

use grapt_client_transport::contract::Method;
use grapt_client_transport::transport::{TransportError, WireRequest};
use http::StatusCode;
use rustls_platform_verifier::BuilderVerifierExt;

use super::{ApiClientError, ClientEndpoint, REQUEST_ALLOWANCE};
use crate::failure::{TransportFailure, TransportStage};
use crate::ClientCredential;

/// The HTTPS clients for one remote service and the credential every
/// request carries.
#[derive(Clone)]
pub(super) struct Remote {
    client: reqwest::Client,
    /// A total timeout covers the whole body, so a stream needs its own
    /// client, bounded per read instead.
    event_client: reqwest::Client,
    credential: Arc<(String, String)>,
}

impl core::fmt::Debug for Remote {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.debug_struct("Remote").finish_non_exhaustive()
    }
}

impl Remote {
    pub(super) fn new(
        request: Duration,
        idle: Duration,
        credential: &ClientCredential,
    ) -> Result<Self, ApiClientError> {
        let (username, secret) = credential.parts();
        Ok(Self {
            client: https_client(Allowance::Request(request))?,
            event_client: https_client(Allowance::EventStream(idle))?,
            credential: Arc::new((username.to_owned(), secret.to_owned())),
        })
    }

    /// Send `request` with `headers`; `timeout` replaces the client's own
    /// allowance for the whole exchange.
    pub(super) async fn send(
        &self,
        endpoint: &ClientEndpoint,
        request: &WireRequest,
        headers: &[(&'static str, String)],
        timeout: Option<Duration>,
    ) -> Result<(StatusCode, Body), ApiClientError> {
        let (method, url) = address(endpoint, request)?;
        let name = format!("{method} {url}");
        let mut builder = self.authorized(self.client.request(method, url));
        if let Some(body) = request.body() {
            builder = builder
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(body.to_vec());
        }
        for (name, value) in headers {
            builder = builder.header(*name, value);
        }
        if let Some(allowance) = timeout {
            builder = builder.timeout(allowance);
        }
        let response = builder
            .send()
            .await
            .map_err(|error| failure(&name, &error))?;
        Ok((response.status(), Body { response, name }))
    }

    /// Open the event stream `request` names, with its `Content-Type`.
    pub(super) async fn subscribe(
        &self,
        endpoint: &ClientEndpoint,
        request: &WireRequest,
        headers: &[(&'static str, String)],
    ) -> Result<(StatusCode, Option<String>, Body), ApiClientError> {
        let (_, url) = address(endpoint, request)?;
        let name = format!("GET {url}");
        let mut builder = self
            .authorized(self.event_client.get(url))
            .header(http::header::ACCEPT, "text/event-stream");
        for (name, value) in headers {
            builder = builder.header(*name, value);
        }
        let response = builder
            .send()
            .await
            .map_err(|error| failure(&name, &error))?;
        let content_type = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        Ok((response.status(), content_type, Body { response, name }))
    }

    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let (username, secret) = &*self.credential;
        request.basic_auth(username, Some(secret))
    }
}

/// A reply's body or an open event stream, read as it arrives.
#[derive(Debug)]
pub(crate) struct Body {
    response: reqwest::Response,
    name: String,
}

impl Body {
    pub(super) async fn chunk(&mut self) -> Result<Option<Vec<u8>>, ApiClientError> {
        self.response
            .chunk()
            .await
            .map(|chunk| chunk.map(|chunk| chunk.to_vec()))
            .map_err(|error| failure(&self.name, &error))
    }
}

/// The method and URL `request` resolves to under the endpoint's root.
fn address(
    endpoint: &ClientEndpoint,
    request: &WireRequest,
) -> Result<(reqwest::Method, reqwest::Url), ApiClientError> {
    let url = endpoint.locate(request)?;
    let method = match request.operation().method() {
        Method::Get => reqwest::Method::GET,
        Method::Post => reqwest::Method::POST,
        Method::Put => reqwest::Method::PUT,
        Method::Patch => reqwest::Method::PATCH,
        Method::Delete => reqwest::Method::DELETE,
    };
    Ok((method, url))
}

/// `error`, with every cause it carries, as the failure of request `name`.
fn failure(name: &str, error: &reqwest::Error) -> ApiClientError {
    let stage = if error.is_timeout() {
        TransportStage::TimedOut
    } else if error.is_connect() {
        TransportStage::Connect
    } else {
        TransportStage::Other
    };
    let mut reason = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        reason.push_str(": ");
        reason.push_str(&cause.to_string());
        source = cause.source();
    }
    ApiClientError::Transport(TransportFailure::new(
        name.to_owned(),
        stage,
        TransportError::Io { reason },
    ))
}

/// How long one request may take.
#[derive(Debug, Clone, Copy)]
enum Allowance {
    /// Connect and complete the response within the carried total.
    Request(Duration),
    /// Unbounded total; each read within the carried idle bound.
    EventStream(Duration),
}

fn https_client(allowance: Allowance) -> Result<reqwest::Client, ApiClientError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| ApiClientError::Tls(error.to_string()))?;
    let tls = builder
        .with_platform_verifier()
        .map_err(|error| ApiClientError::Tls(error.to_string()))?
        .with_no_client_auth();
    let builder = reqwest::Client::builder().connect_timeout(REQUEST_ALLOWANCE);
    let builder = match allowance {
        Allowance::Request(total) => builder.timeout(total),
        Allowance::EventStream(idle) => builder.read_timeout(idle),
    };
    builder
        .pool_max_idle_per_host(0)
        .pool_idle_timeout(None)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .use_preconfigured_tls(tls)
        .https_only(true)
        .build()
        .map_err(|error| ApiClientError::Build(error.to_string()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// Every source file outside this module, by its path under `src`.
    fn sources(directory: &Path, found: &mut Vec<(String, String)>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                sources(&path, found)?;
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                found.push((path.display().to_string(), std::fs::read_to_string(&path)?));
            }
        }
        Ok(())
    }

    #[test]
    fn only_the_remote_client_names_the_http_and_tls_crates() -> std::io::Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let this = root.join("client").join("remote.rs").display().to_string();
        let mut files = Vec::new();
        sources(&root, &mut files)?;
        assert!(
            files.len() > 100,
            "the source walk found too little: {}",
            files.len()
        );
        let leaks: Vec<&str> = files
            .iter()
            .filter(|(path, text)| {
                *path != this && ["reqwest", "rustls"].iter().any(|name| text.contains(name))
            })
            .map(|(path, _)| path.as_str())
            .collect();
        assert!(leaks.is_empty(), "outside client/remote.rs: {leaks:?}");
        Ok(())
    }
}
