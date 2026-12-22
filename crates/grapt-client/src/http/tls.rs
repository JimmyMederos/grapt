//! HTTPS transport with platform trust and bounded reads.
use std::sync::Arc;
use std::time::Duration;

use crate::contract::Method;
use crate::transport::{TransportError, WireRequest};
use reqwest::{header, StatusCode, Url};
use rustls_platform_verifier::BuilderVerifierExt;

use super::{TransportFailure, TransportStage};

#[derive(Debug, thiserror::Error)]
pub enum TlsBuildError {
    #[error("TLS client construction failed: {0}")]
    Tls(String),
    #[error("HTTP client construction failed: {0}")]
    Http(String),
}

/// The HTTPS clients for one remote service and the credential every
/// request carries.
#[derive(Clone)]
pub struct RemoteTls {
    client: reqwest::Client,
    /// A total timeout covers the whole body, so a stream needs its own
    /// client, bounded per read instead.
    event_client: reqwest::Client,
    credential: Arc<(String, String)>,
}

impl core::fmt::Debug for RemoteTls {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.debug_struct("RemoteTls").finish_non_exhaustive()
    }
}

impl RemoteTls {
    pub fn new(
        request: Duration,
        idle: Duration,
        credential: (&str, &str),
    ) -> Result<Self, TlsBuildError> {
        let (username, secret) = credential;
        Ok(Self {
            client: https_client(request, Allowance::Request(request))?,
            event_client: https_client(request, Allowance::EventStream(idle))?,
            credential: Arc::new((username.to_owned(), secret.to_owned())),
        })
    }

    /// Send `request` with `headers`; `timeout` replaces the client's own
    /// allowance for the whole exchange.
    pub async fn send(
        &self,
        url: Url,
        request: &WireRequest,
        headers: &[(&'static str, String)],
        timeout: Option<Duration>,
    ) -> Result<(StatusCode, Option<Duration>, TlsReply), TransportFailure> {
        let method = method(request.operation().method());
        let name = format!("{method} {url}");
        let mut builder = self.authorized(self.client.request(method, url));
        if let Some(body) = request.body() {
            builder = builder
                .header(header::CONTENT_TYPE, "application/json")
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
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(super::parse_retry_after_seconds);
        Ok((response.status(), retry_after, TlsReply { response, name }))
    }

    /// Open the event stream `request` names, with its `Content-Type`.
    pub async fn subscribe(
        &self,
        url: Url,
        headers: &[(&'static str, String)],
    ) -> Result<(StatusCode, Option<String>, TlsReply), TransportFailure> {
        let name = format!("GET {url}");
        let mut builder = self
            .authorized(self.event_client.get(url))
            .header(header::ACCEPT, "text/event-stream");
        for (name, value) in headers {
            builder = builder.header(*name, value);
        }
        let response = builder
            .send()
            .await
            .map_err(|error| failure(&name, &error))?;
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        Ok((response.status(), content_type, TlsReply { response, name }))
    }

    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let (username, secret) = &*self.credential;
        request.basic_auth(username, Some(secret))
    }
}

/// A reply's body or an open event stream, read as it arrives.
#[derive(Debug)]
pub struct TlsReply {
    response: reqwest::Response,
    name: String,
}

impl TlsReply {
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportFailure> {
        self.response
            .chunk()
            .await
            .map(|chunk| chunk.map(|chunk| chunk.to_vec()))
            .map_err(|error| failure(&self.name, &error))
    }
}

fn method(method: Method) -> reqwest::Method {
    match method {
        Method::Get => reqwest::Method::GET,
        Method::Post => reqwest::Method::POST,
        Method::Put => reqwest::Method::PUT,
        Method::Patch => reqwest::Method::PATCH,
        Method::Delete => reqwest::Method::DELETE,
    }
}

/// `error`, with every cause it carries, as the failure of request `name`.
fn failure(name: &str, error: &reqwest::Error) -> TransportFailure {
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
    TransportFailure::new(name.to_owned(), stage, TransportError::Io { reason })
}

/// How long one request may take.
#[derive(Debug, Clone, Copy)]
enum Allowance {
    /// Connect and complete the response within the carried total.
    Request(Duration),
    /// Unbounded total; each read within the carried idle bound.
    EventStream(Duration),
}

fn https_client(connect: Duration, allowance: Allowance) -> Result<reqwest::Client, TlsBuildError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| TlsBuildError::Tls(error.to_string()))?;
    let tls = builder
        .with_platform_verifier()
        .map_err(|error| TlsBuildError::Tls(error.to_string()))?
        .with_no_client_auth();
    let builder = reqwest::Client::builder().connect_timeout(connect);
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
        .map_err(|error| TlsBuildError::Http(error.to_string()))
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
        let this = root.join("http").join("tls.rs").display().to_string();
        let mut files = Vec::new();
        sources(&root, &mut files)?;
        sources(&root.join("../../grapt-cli/src"), &mut files)?;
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
        assert!(leaks.is_empty(), "outside http/tls.rs: {leaks:?}");
        Ok(())
    }
}
