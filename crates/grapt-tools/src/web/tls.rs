//! Process-wide cached platform-verifier TLS base and SSRF-pinned DNS.

use reqwest::dns;
use rustls_platform_verifier::BuilderVerifierExt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};

/// Errors produced while initializing the shared `rustls` platform-verifier
/// configuration. Variants preserve the exact underlying cause.
#[derive(Debug, thiserror::Error)]
pub enum TlsInitError {
    #[error("TLS protocol initialization failed")]
    Protocol(#[source] rustls::Error),
    #[error("TLS platform trust store initialization failed")]
    Trust(#[source] rustls::Error),
    #[error("TLS initialization worker failed")]
    Worker(#[source] tokio::task::JoinError),
}

static TLS_BUILD: Mutex<()> = Mutex::new(());
/// Cached base config with `Resumption::disabled()` so the OS CA trust store
/// is loaded once per process and no session-ticket cache is ever shared across
/// independent clients.
static BASE_TLS: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();

#[cfg(test)]
static TLS_CONSTRUCTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn build_base_tls() -> Result<Arc<rustls::ClientConfig>, TlsInitError> {
    #[cfg(test)]
    TLS_CONSTRUCTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(TlsInitError::Protocol)?;
    let mut config = builder
        .with_platform_verifier()
        .map_err(TlsInitError::Trust)?
        .with_no_client_auth();
    // Base never carries a shared ClientSessionMemoryCache.
    config.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(config))
}

fn base_tls_config() -> Result<&'static Arc<rustls::ClientConfig>, TlsInitError> {
    if let Some(config) = BASE_TLS.get() {
        return Ok(config);
    }
    let _guard = TLS_BUILD.lock();
    if let Some(config) = BASE_TLS.get() {
        return Ok(config);
    }
    let config = build_base_tls()?;
    Ok(BASE_TLS.get_or_init(|| config))
}

fn isolated_resumption_config(base: &rustls::ClientConfig) -> Arc<rustls::ClientConfig> {
    let mut config = base.clone();
    // Give every caller its own in-memory session cache so untrusted plugins,
    // MCP servers, and OAuth clients never share TLS session tickets.
    config.resumption = rustls::client::Resumption::in_memory_sessions(256);
    Arc::new(config)
}

/// Build a `rustls::ClientConfig` backed by the process-wide cached OS CA
/// trust store and `ring` crypto provider, with a fresh per-client TLS session
/// resumption store.
///
/// Concurrent cold starts load the OS trust store at most once; a transient
/// failure leaves the cache empty so the next caller retries.
pub fn platform_tls_config() -> Result<Arc<rustls::ClientConfig>, TlsInitError> {
    Ok(isolated_resumption_config(base_tls_config()?))
}

/// Non-blocking async variant of [`platform_tls_config`]: warm hits return
/// directly from `OnceLock` with zero blocking, while cold trust-store loading
/// runs on `tokio::task::spawn_blocking`.
pub async fn platform_tls_config_async() -> Result<Arc<rustls::ClientConfig>, TlsInitError> {
    if let Some(base) = BASE_TLS.get() {
        return Ok(isolated_resumption_config(base));
    }
    tokio::task::spawn_blocking(platform_tls_config)
        .await
        .map_err(TlsInitError::Worker)?
}

/// Process-wide cached `rustls::ClientConfig` with TLS session resumption
/// disabled, reusing the shared platform verifier without reloading OS roots.
pub fn platform_tls_config_no_resumption(
) -> Result<&'static Arc<rustls::ClientConfig>, TlsInitError> {
    base_tls_config()
}

/// Non-blocking async variant of [`platform_tls_config_no_resumption`].
pub async fn platform_tls_config_no_resumption_async(
) -> Result<&'static Arc<rustls::ClientConfig>, TlsInitError> {
    if let Some(base) = BASE_TLS.get() {
        return Ok(base);
    }
    tokio::task::spawn_blocking(platform_tls_config_no_resumption)
        .await
        .map_err(TlsInitError::Worker)?
}

/// DNS resolver pinned to a single validated `(host, addresses)` binding.
///
/// DNS cannot fall back to a fresh OS lookup inside the HTTP client: any
/// lookup for a hostname other than `host` fails closed with `PermissionDenied`.
#[derive(Debug)]
pub struct PinnedDns {
    host: String,
    addresses: Vec<SocketAddr>,
    unbound_message: &'static str,
}

impl PinnedDns {
    pub fn new(host: String, addresses: Vec<SocketAddr>) -> Self {
        Self::with_unbound_message(host, addresses, "unbound web host")
    }

    pub fn with_unbound_message(
        host: String,
        addresses: Vec<SocketAddr>,
        unbound_message: &'static str,
    ) -> Self {
        Self {
            host,
            addresses,
            unbound_message,
        }
    }
}

impl dns::Resolve for PinnedDns {
    fn resolve(&self, name: dns::Name) -> dns::Resolving {
        let addresses = (name.as_str() == self.host).then(|| self.addresses.clone());
        let message = self.unbound_message;
        Box::pin(async move {
            match addresses {
                Some(addresses) => Ok(Box::new(addresses.into_iter()) as dns::Addrs),
                None => Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    message,
                ))
                    as Box<dyn std::error::Error + Send + Sync>),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::dns::Resolve;
    use std::net::{IpAddr, Ipv4Addr};
    use std::str::FromStr;

    #[test]
    fn concurrent_cold_starts_build_platform_tls_base_once_with_isolated_resumption(
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        const CALLERS: usize = 8;
        let barrier = Arc::new(std::sync::Barrier::new(CALLERS));
        let threads: Vec<_> = (0..CALLERS)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || -> Result<_, TlsInitError> {
                    barrier.wait();
                    let isolated = platform_tls_config()?;
                    let no_resumption = platform_tls_config_no_resumption()?;
                    Ok((isolated, no_resumption))
                })
            })
            .collect();
        let mut results = Vec::with_capacity(CALLERS);
        for handle in threads {
            let pair = handle.join().map_err(|_| "tls init thread panicked")??;
            results.push(pair);
        }
        // Every caller shares the single cached no-resumption base and crypto
        // provider, while each `platform_tls_config()` returns a distinct
        // `Arc<ClientConfig>` carrying its own isolated resumption store.
        assert!(results.iter().all(|(isolated, no_resumption)| {
            std::ptr::eq(*no_resumption, results[0].1)
                && Arc::ptr_eq(isolated.crypto_provider(), results[0].0.crypto_provider())
        }));
        for i in 0..results.len() {
            for j in (i + 1)..results.len() {
                assert!(
                    !Arc::ptr_eq(&results[i].0, &results[j].0),
                    "platform_tls_config() must return an isolated ClientConfig per caller"
                );
            }
        }
        assert!(
            TLS_CONSTRUCTS.load(std::sync::atomic::Ordering::SeqCst) <= 1,
            "platform TLS trust store must be loaded at most once across callers"
        );
        Ok(())
    }

    #[tokio::test]
    async fn async_platform_tls_config_isolates_resumption_per_call(
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let first = platform_tls_config_async().await?;
        let second = platform_tls_config_async().await?;
        let base_a = platform_tls_config_no_resumption_async().await?;
        let base_b = platform_tls_config_no_resumption_async().await?;

        assert!(!Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(
            first.crypto_provider(),
            second.crypto_provider()
        ));
        assert!(std::ptr::eq(base_a, base_b));
        Ok(())
    }

    #[tokio::test]
    async fn pinned_dns_serves_exact_host_and_preserves_refusal_message(
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)), 443);
        let resolver = PinnedDns::with_unbound_message(
            "pinned.example".to_owned(),
            vec![addr],
            "custom_unbound_error",
        );
        let resolved: Vec<SocketAddr> = resolver
            .resolve(dns::Name::from_str("pinned.example")?)
            .await?
            .collect();
        assert_eq!(resolved, vec![addr]);

        let err = resolver
            .resolve(dns::Name::from_str("other.example")?)
            .await
            .err()
            .ok_or("expected refusal for other host")?;
        assert!(err.to_string().contains("custom_unbound_error"), "{err}");
        Ok(())
    }
}
