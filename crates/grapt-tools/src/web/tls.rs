//! Process-wide cached platform-verifier TLS configurations and SSRF-pinned DNS.

use reqwest::dns;
use rustls_platform_verifier::BuilderVerifierExt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};

/// Errors produced while initializing the shared `rustls` platform-verifier
/// configuration. Variants preserve the exact underlying `rustls::Error` cause.
#[derive(Debug, thiserror::Error)]
pub enum TlsInitError {
    #[error("TLS protocol initialization failed")]
    Protocol(#[source] rustls::Error),
    #[error("TLS platform trust store initialization failed")]
    Trust(#[source] rustls::Error),
}

static TLS_BUILD: Mutex<()> = Mutex::new(());
static SHARED_TLS: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
static NO_RESUMPTION_TLS: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();

#[cfg(test)]
static TLS_CONSTRUCTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn build_shared_tls() -> Result<Arc<rustls::ClientConfig>, TlsInitError> {
    #[cfg(test)]
    TLS_CONSTRUCTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(TlsInitError::Protocol)?;
    let config = builder
        .with_platform_verifier()
        .map_err(TlsInitError::Trust)?;
    Ok(Arc::new(config.with_no_client_auth()))
}

/// Process-wide cached `rustls::ClientConfig` backed by the OS CA trust store
/// and the `ring` crypto provider (without touching the process-global default).
///
/// Concurrent cold starts construct at most one configuration; a transient
/// failure leaves the cache empty so the next caller retries.
pub fn platform_tls_config() -> Result<&'static Arc<rustls::ClientConfig>, TlsInitError> {
    if let Some(config) = SHARED_TLS.get() {
        return Ok(config);
    }
    let _guard = TLS_BUILD.lock();
    if let Some(config) = SHARED_TLS.get() {
        return Ok(config);
    }
    let config = build_shared_tls()?;
    Ok(SHARED_TLS.get_or_init(|| config))
}

/// Process-wide cached `rustls::ClientConfig` with TLS session resumption
/// disabled, reusing the shared platform verifier without reloading OS roots.
pub fn platform_tls_config_no_resumption(
) -> Result<&'static Arc<rustls::ClientConfig>, TlsInitError> {
    if let Some(config) = NO_RESUMPTION_TLS.get() {
        return Ok(config);
    }
    let base = platform_tls_config()?;
    let _guard = TLS_BUILD.lock();
    if let Some(config) = NO_RESUMPTION_TLS.get() {
        return Ok(config);
    }
    let mut config = (**base).clone();
    // Independent fetches must still authenticate a full TLS handshake.
    config.resumption = rustls::client::Resumption::disabled();
    let config = Arc::new(config);
    Ok(NO_RESUMPTION_TLS.get_or_init(|| config))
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
    fn concurrent_cold_starts_build_platform_tls_config_once(
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        const CALLERS: usize = 8;
        let barrier = Arc::new(std::sync::Barrier::new(CALLERS));
        let threads: Vec<_> = (0..CALLERS)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || -> Result<_, TlsInitError> {
                    barrier.wait();
                    let shared = platform_tls_config()?;
                    let no_resumption = platform_tls_config_no_resumption()?;
                    Ok((shared, no_resumption))
                })
            })
            .collect();
        let mut results = Vec::with_capacity(CALLERS);
        for handle in threads {
            let pair = handle.join().map_err(|_| "tls init thread panicked")??;
            results.push(pair);
        }
        assert!(results.iter().all(|(shared, no_resumption)| {
            std::ptr::eq(*shared, results[0].0) && std::ptr::eq(*no_resumption, results[0].1)
        }));
        assert!(
            TLS_CONSTRUCTS.load(std::sync::atomic::Ordering::SeqCst) <= 1,
            "platform TLS trust store must be loaded at most once across callers"
        );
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
