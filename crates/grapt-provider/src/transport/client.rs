//! TLS and HTTP client construction, shared by every route family.
//!
//! Shared by the ChatGPT/Codex route and the other provider routes.
//! None of it is protocol: the `ring` provider, the refusal of redirects,
//! and proxies are shared by all providers. HTTPS endpoints also retain the
//! client's scheme guard. Only parsed literal loopback HTTP endpoints select
//! the local client, through the ordinary endpoint resolver.

use std::sync::Arc;
use std::time::Duration;

use crate::codex::{CodexDeadlines, CodexError};

/// Build the rustls configuration for one client.
///
/// The `ring` provider is constructed here and installed into
/// this one `ClientConfig`. `CryptoProvider::install_default` is **not** called
/// — a process-global provider is shared mutable state a library must not set
/// on its embedder's behalf, and a second caller installing a different one
/// would be a silent, order-dependent change of the TLS stack.
pub(crate) fn tls_config() -> Result<rustls::ClientConfig, CodexError> {
    use rustls_platform_verifier::BuilderVerifierExt;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = match rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
    {
        Ok(builder) => builder,
        Err(error) => {
            return Err(CodexError::Tls {
                reason: error.to_string(),
            })
        }
    };
    match builder.with_platform_verifier() {
        Ok(builder) => {
            let mut config = builder.with_no_client_auth();
            // A preconfigured rustls client does not receive reqwest's ALPN
            // defaults. Negotiate HTTP/2 when supported, with HTTP/1.1 fallback.
            config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            Ok(config)
        }
        Err(error) => Err(CodexError::Tls {
            reason: error.to_string(),
        }),
    }
}

/// The settings shared by production and by the loopback fixtures.
///
/// A lazy pool in `client_pool` is scoped to account, credential version and
/// route origin; authentication is still placed per request. Retain at most
/// one idle connection per host for 90 seconds. Redirects are refused
/// because a redirect would re-send the `Authorization` header to a host this
/// attempt never resolved. Proxies are refused because ambient proxy
/// configuration is exactly the egress dimension the capability lattice is
/// supposed to govern.
pub(crate) fn base_client_builder(deadlines: CodexDeadlines) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(deadlines.connect())
        .pool_max_idle_per_host(1)
        .pool_idle_timeout(Duration::from_secs(90))
        .http2_keep_alive_interval(Some(Duration::from_secs(15)))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true)
        .http2_adaptive_window(true)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
}

/// The client selected for HTTPS endpoints.
pub(crate) fn build_client(deadlines: CodexDeadlines) -> Result<reqwest::Client, CodexError> {
    let tls = tls_config()?;
    match base_client_builder(deadlines)
        .use_preconfigured_tls(tls)
        .https_only(true)
        .build()
    {
        Ok(client) => Ok(client),
        Err(error) => Err(CodexError::ClientBuild {
            reason: error.to_string(),
        }),
    }
}

/// Selected only after the route resolver admits literal loopback HTTP, or
/// by fixtures that already carry parsed loopback authority. Redirects and
/// proxies remain disabled, so the client cannot escape its bound endpoint.
pub(crate) fn build_loopback_client(
    deadlines: CodexDeadlines,
) -> Result<reqwest::Client, CodexError> {
    // The same TLS configuration as production — `rustls-no-provider` requires
    // one on every client, and building the loopback client identically means
    // the ONLY difference between the two paths is the `https_only(true)` line
    // production adds. Comparing these two functions exposes that difference.
    let tls = tls_config()?;
    match base_client_builder(deadlines)
        .use_preconfigured_tls(tls)
        .build()
    {
        Ok(client) => Ok(client),
        Err(error) => Err(CodexError::ClientBuild {
            reason: error.to_string(),
        }),
    }
}

/// Shared HTTPS client builder taking a caller-supplied `rustls::ClientConfig`.
///
/// Both production (`build_client_with_proxy`) and test (`build_client_with_roots`)
/// pass through this single `.proxy(...)` + `.use_preconfigured_tls(...)` +
/// `.https_only(true)` path, differing only in their trust roots.
fn build_https_client_with_tls(
    deadlines: CodexDeadlines,
    proxy: Option<&crate::HttpsProxy>,
    tls: rustls::ClientConfig,
) -> Result<reqwest::Client, CodexError> {
    let mut builder = base_client_builder(deadlines);
    if let Some(proxy) = proxy {
        let reqwest_proxy = proxy
            .to_reqwest_proxy()
            .map_err(|_| CodexError::ClientBuild {
                reason: "the configured HTTPS proxy could not be initialized".to_owned(),
            })?;
        builder = builder.proxy(reqwest_proxy);
    }
    builder
        .use_preconfigured_tls(tls)
        .https_only(true)
        .build()
        .map_err(|_| CodexError::ClientBuild {
            reason: "the HTTPS provider client could not be constructed with the configured proxy"
                .to_owned(),
        })
}

/// Build an HTTPS client that routes non-loopback targets through an explicit,
/// user-owned [`crate::HttpsProxy`] while preserving full TLS verification.
pub(crate) fn build_client_with_proxy(
    deadlines: CodexDeadlines,
    proxy: &crate::HttpsProxy,
) -> Result<reqwest::Client, CodexError> {
    build_https_client_with_tls(deadlines, Some(proxy), tls_config()?)
}

#[cfg(test)]
pub(crate) fn build_client_with_roots(
    deadlines: CodexDeadlines,
    proxy: Option<&crate::HttpsProxy>,
    roots: &rustls::RootCertStore,
) -> Result<reqwest::Client, CodexError> {
    let prov = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(prov)
        .with_safe_default_protocol_versions()
        .map_err(|e| CodexError::Tls {
            reason: e.to_string(),
        })?
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    build_https_client_with_tls(deadlines, proxy, tls)
}

/// How [`super::client_pool::ScopedClients`] constructs an HTTP client.
///
/// Loopback factories cannot carry an external proxy by construction.
#[derive(Clone)]
pub(crate) enum ClientFactory {
    Https {
        proxy: Option<crate::HttpsProxy>,
        #[cfg(test)]
        test_roots: Option<Arc<rustls::RootCertStore>>,
    },
    Loopback,
}

impl ClientFactory {
    pub(crate) fn https() -> Self {
        Self::Https {
            proxy: None,
            #[cfg(test)]
            test_roots: None,
        }
    }

    pub(crate) fn loopback() -> Self {
        Self::Loopback
    }

    pub(crate) fn uses_https_proxy(&self) -> bool {
        matches!(self, Self::Https { proxy: Some(_), .. })
    }

    pub(crate) fn with_https_proxy(mut self, proxy: Option<crate::HttpsProxy>) -> Self {
        if let Self::Https { proxy: slot, .. } = &mut self {
            *slot = proxy;
        }
        self
    }

    #[cfg(test)]
    pub(crate) fn with_test_roots(mut self, roots: Arc<rustls::RootCertStore>) -> Self {
        if let Self::Https { test_roots, .. } = &mut self {
            *test_roots = Some(roots);
        }
        self
    }

    pub(crate) fn build(&self, deadlines: CodexDeadlines) -> Result<reqwest::Client, CodexError> {
        match self {
            #[cfg(test)]
            Self::Https {
                proxy,
                test_roots: Some(roots),
            } => build_client_with_roots(deadlines, proxy.as_ref(), roots),
            Self::Https {
                proxy: Some(proxy), ..
            } => build_client_with_proxy(deadlines, proxy),
            Self::Https { proxy: None, .. } => build_client(deadlines),
            Self::Loopback => build_loopback_client(deadlines),
        }
    }
}
