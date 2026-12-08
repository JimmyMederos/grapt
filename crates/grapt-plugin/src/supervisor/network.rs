// Copyright 2023-2026 SpaceXAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: declaration-bound HTTP(S), pinned DNS, bounded payloads
// and generation retirement, without ambient proxy or automatic redirects.

//! Bounded HTTP(S) broker. The guest has no native socket authority.
use crate::error::NetworkError;
use crate::PluginAccess;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::{dns, header, Client, Method};
use rustls_platform_verifier::BuilderVerifierExt;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const BODY_MAX: usize = 128 * 1024;
const HEADERS_MAX: usize = 16 * 1024;
static DNS_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static TLS: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
#[cfg(test)]
static RUNTIME_CONSTRUCTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static TLS_CONSTRUCTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Serializes the fallible cold-start builds: concurrent cold starts
/// construct at most one runtime and one TLS configuration, the slots keep
/// the first success, and a failed build is retried by the next caller.
static BUILD: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The one serialized cold-start path. The fast path answers a built slot
/// without the guard; a failed build never touches the slot, so the next
/// caller retries the bounded build and a transient resource failure
/// recovers instead of killing the broker for the process lifetime, and
/// each refusal keeps the builder's own error as its cause.
fn build_shared<T, E>(
    slot: &std::sync::OnceLock<T>,
    construct: impl FnOnce() -> Result<T, E>,
) -> Result<&T, E> {
    if let Some(value) = slot.get() {
        return Ok(value);
    }
    // A builder that panicked poisoned the build mutex; the guard protects
    // the build section, not shared state, so the next caller recovers the
    // guard and retries instead of failing the broker for the process life.
    let _guard = BUILD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(value) = slot.get() {
        return Ok(value);
    }
    let value = construct()?;
    // Under the build guard the slot is still empty, so this build wins;
    // `get_or_init` keeps the first success without a failure path.
    Ok(slot.get_or_init(|| value))
}

/// The broker's runtime, built once and shared by every fetch.
fn broker_runtime() -> Result<&'static tokio::runtime::Runtime, NetworkError> {
    build_shared(&RUNTIME, || {
        #[cfg(test)]
        RUNTIME_CONSTRUCTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .map_err(NetworkError::RuntimeUnavailable)
    })
}

/// The broker's TLS configuration, built once and shared. As with the
/// runtime, a failed initialization is retried with its real cause kept.
fn broker_tls() -> Result<&'static Arc<rustls::ClientConfig>, NetworkError> {
    build_shared(&TLS, || {
        #[cfg(test)]
        TLS_CONSTRUCTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(NetworkError::TlsProtocol)?;
        let config = builder
            .with_platform_verifier()
            .map_err(NetworkError::TlsTrust)?;
        Ok(Arc::new(config.with_no_client_auth()))
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchRequest {
    url: String,
    method: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
}

#[derive(Debug)]
struct PinnedDns {
    host: String,
    addresses: Vec<SocketAddr>,
}
impl dns::Resolve for PinnedDns {
    fn resolve(&self, name: dns::Name) -> dns::Resolving {
        let addresses = (name.as_str() == self.host).then(|| self.addresses.clone());
        Box::pin(async move {
            match addresses {
                Some(addresses) => Ok(Box::new(addresses.into_iter()) as dns::Addrs),
                None => Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "plugin_network_dns_unbound",
                ))
                    as Box<dyn std::error::Error + Send + Sync>),
            }
        })
    }
}

pub(super) fn fetch(
    access: &PluginAccess,
    live: impl Fn() -> bool,
    payload: Value,
    frame: usize,
) -> Result<Value, NetworkError> {
    if !live() {
        return Err(NetworkError::CallClosed);
    }
    let request: FetchRequest =
        serde_json::from_value(payload).map_err(NetworkError::MalformedRequest)?;
    let (url, allow_loopback) = access.admit_url(&request.url)?;
    let limit = BODY_MAX.min(frame / 8);
    if request.headers.len() > 64
        || request
            .headers
            .iter()
            .map(|(name, value)| name.len() + value.len())
            .sum::<usize>()
            > HEADERS_MAX
    {
        return Err(NetworkError::RequestHeadersBound);
    }
    let body = match request.body {
        Some(body) if body.len() <= limit.div_ceil(3) * 4 => {
            STANDARD.decode(body).map_err(NetworkError::MalformedBody)?
        }
        Some(_) => return Err(NetworkError::RequestBodyBound),
        None => Vec::new(),
    };
    if body.len() > limit {
        return Err(NetworkError::RequestBodyBound);
    }
    let method = Method::from_bytes(request.method.as_bytes())
        .map_err(|error| NetworkError::InvalidMethod(Box::new(error)))?;
    if ![
        Method::GET,
        Method::HEAD,
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
        Method::OPTIONS,
    ]
    .contains(&method)
    {
        return Err(NetworkError::MethodDenied);
    }
    let mut headers = header::HeaderMap::new();
    for (name, value) in request.headers {
        let name = header::HeaderName::from_bytes(name.as_bytes())
            .map_err(NetworkError::InvalidHeaderName)?;
        if matches!(
            name.as_str(),
            "host"
                | "connection"
                | "upgrade"
                | "proxy-authorization"
                | "proxy-connection"
                | "transfer-encoding"
                | "content-length"
        ) {
            return Err(NetworkError::RoutingHeadersDenied);
        }
        let value =
            header::HeaderValue::from_str(&value).map_err(NetworkError::InvalidHeaderValue)?;
        headers.append(name, value);
    }
    headers.insert(
        header::ACCEPT_ENCODING,
        header::HeaderValue::from_static("identity"),
    );
    let runtime = broker_runtime()?;
    runtime.block_on(async {
        let retired = async {
            while live() { tokio::time::sleep(Duration::from_millis(20)).await; }
            Err(NetworkError::Retired)
        };
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(30), exchange(url, method, headers, body, limit, allow_loopback)) =>
                result.map_err(NetworkError::ExchangeTimeout)?,
            result = retired => result,
        }
    })
}

async fn resolve_pinned_addresses<F>(
    host: &str,
    port: u16,
    allow_loopback: bool,
    lookup: F,
) -> Result<Vec<SocketAddr>, NetworkError>
where
    F: FnOnce(&str, u16) -> Result<Vec<SocketAddr>, NetworkError> + Send + 'static,
{
    // The permit moves into the resolver worker: a timed-out OS lookup keeps
    // its slot until it actually exits, so cancellation cannot queue unbounded
    // background lookups. Every connected address belongs to this admitted host.
    let permit = DNS_SLOTS
        .acquire()
        .await
        .map_err(NetworkError::ResolverClosed)?;
    let resolve_host = host.to_owned();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let addresses = lookup(resolve_host.as_str(), port)?;
        grapt_tools::web::validate_public_addresses(addresses, allow_loopback).map_err(|error| {
            match error {
                grapt_tools::web::FetchError::Address => NetworkError::BlockedAddress(error),
                // `validate_public_addresses` can only refuse an address or
                // the lookup count; every other variant is unreachable here
                // and fails closed as the count refusal.
                grapt_tools::web::FetchError::Url
                | grapt_tools::web::FetchError::Dns
                | grapt_tools::web::FetchError::Budget
                | grapt_tools::web::FetchError::TimedOut
                | grapt_tools::web::FetchError::Client
                | grapt_tools::web::FetchError::Transport
                | grapt_tools::web::FetchError::Status(_)
                | grapt_tools::web::FetchError::Headers
                | grapt_tools::web::FetchError::Redirect
                | grapt_tools::web::FetchError::Oversized
                | grapt_tools::web::FetchError::ContentType
                | grapt_tools::web::FetchError::Encoding
                | grapt_tools::web::FetchError::HtmlComplexity
                | grapt_tools::web::FetchError::Html => NetworkError::LookupCount,
            }
        })
    })
    .await
    .map_err(NetworkError::ResolverWorker)?
}

const MAX_DNS_ANSWERS: usize = 32;

fn os_lookup(host: &str, port: u16) -> Result<Vec<SocketAddr>, NetworkError> {
    (host, port)
        .to_socket_addrs()
        .map(|iter| iter.take(MAX_DNS_ANSWERS + 1).collect())
        .map_err(NetworkError::LookupFailed)
}

async fn exchange(
    url: url::Url,
    method: Method,
    headers: header::HeaderMap,
    body: Vec<u8>,
    limit: usize,
    allow_loopback: bool,
) -> Result<Value, NetworkError> {
    exchange_with_lookup(url, method, headers, body, limit, allow_loopback, os_lookup).await
}

async fn exchange_with_lookup<F>(
    url: url::Url,
    method: Method,
    headers: header::HeaderMap,
    body: Vec<u8>,
    limit: usize,
    allow_loopback: bool,
    lookup: F,
) -> Result<Value, NetworkError>
where
    F: FnOnce(&str, u16) -> Result<Vec<SocketAddr>, NetworkError> + Send + 'static,
{
    let host = url
        .host_str()
        .ok_or(NetworkError::MissingHost)?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = url
        .port_or_known_default()
        .ok_or(NetworkError::MissingPort)?;
    let addresses = resolve_pinned_addresses(&host, port, allow_loopback, lookup).await?;
    let tls = broker_tls()?;
    let client = Client::builder()
        .use_preconfigured_tls((**tls).clone())
        .dns_resolver(Arc::new(PinnedDns { host, addresses }))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(0)
        .http2_max_header_list_size(HEADERS_MAX as u32)
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .build()
        .map_err(NetworkError::ClientUnavailable)?;
    let mut response = client
        .request(method, url)
        .headers(headers)
        .body(body)
        .send()
        .await
        .map_err(NetworkError::ExchangeFailed)?;
    if response.headers().len() > 64
        || response
            .headers()
            .iter()
            .map(|(name, value)| name.as_str().len() + value.len())
            .sum::<usize>()
            > HEADERS_MAX
    {
        return Err(NetworkError::ResponseHeadersBound);
    }
    if response.status() == reqwest::StatusCode::SWITCHING_PROTOCOLS {
        return Err(NetworkError::UpgradeDenied);
    }
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            value
                .to_str()
                .map(|value| (name.as_str().to_owned(), value.to_owned()))
                .map_err(NetworkError::ResponseHeaderNotText)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(NetworkError::BodyFailed)? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(NetworkError::ResponseBodyBound);
        }
        body.extend_from_slice(&chunk);
    }
    // Redirects return to the bridge. Each new origin must be admitted again;
    // authentication headers are never forwarded by an automatic host redirect.
    Ok(json!({ "status": status, "headers": headers, "body": STANDARD.encode(body) }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::dns::Resolve;
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener};
    use std::str::FromStr;

    #[tokio::test]
    async fn pinned_dns_serves_only_admitted_host_addresses(
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let pinned = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)), 443);
        let resolver = PinnedDns {
            host: "api.example".to_owned(),
            addresses: vec![pinned],
        };
        let resolved: Vec<SocketAddr> = resolver
            .resolve(dns::Name::from_str("api.example")?)
            .await?
            .collect();
        assert_eq!(resolved, vec![pinned]);

        let refused = resolver
            .resolve(dns::Name::from_str("rebound.example")?)
            .await;
        assert!(refused.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn exchange_refuses_non_public_dns_answers_before_transport(
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let loopback = listener.local_addr()?;

        let doc_public = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)), 443);
        let metadata = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), 80);
        let private = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 443);
        let link_local_v6 =
            SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)), 443);

        let url = url::Url::parse("https://rebind.example/data")?;
        for answers in [
            vec![loopback],
            vec![metadata],
            vec![private],
            vec![link_local_v6],
            vec![doc_public],
        ] {
            let error = exchange_with_lookup(
                url.clone(),
                Method::GET,
                header::HeaderMap::new(),
                Vec::new(),
                1024,
                false,
                move |_, _| Ok(answers),
            )
            .await
            .err()
            .ok_or("expected SSRF refusal before transport")?;
            assert!(
                error.to_string().starts_with("plugin_network_blocked:"),
                "expected plugin_network_blocked, got {error}"
            );
        }

        // Mixed-answer check under a loopback grant: answer #1 (`loopback`) is
        // explicitly admitted, so refusal proves validation inspects answer #2 before transport.
        for still_blocked in [
            vec![metadata],
            vec![private],
            vec![loopback, metadata],
            vec![loopback, private],
            vec![loopback, link_local_v6],
            vec![loopback, doc_public],
        ] {
            let error = exchange_with_lookup(
                url.clone(),
                Method::GET,
                header::HeaderMap::new(),
                Vec::new(),
                1024,
                true,
                move |_, _| Ok(still_blocked),
            )
            .await
            .err()
            .ok_or("expected SSRF refusal under loopback grant")?;
            assert!(
                error.to_string().starts_with("plugin_network_blocked:"),
                "expected plugin_network_blocked, got {error}"
            );
        }

        // Prove no TCP connection reached the loopback listener.
        assert!(matches!(
            listener.accept(),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock
        ));
        Ok(())
    }

    /// Concurrent cold starts resolve to the one shared broker runtime and
    /// TLS configuration: no caller constructs its own.
    #[test]
    fn concurrent_cold_starts_share_one_broker_runtime_and_tls_config(
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        const CALLERS: usize = 8;
        let barrier = Arc::new(std::sync::Barrier::new(CALLERS));
        let spawned: Vec<_> = (0..CALLERS)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || -> Result<_, NetworkError> {
                    barrier.wait();
                    let runtime = broker_runtime()?;
                    let tls = broker_tls()?;
                    Ok((runtime, tls))
                })
            })
            .collect();
        let mut results = Vec::new();
        for spawn in spawned {
            let joined = spawn.join().map_err(|_| "the cold-start caller panicked")?;
            results.push(joined?);
        }
        assert!(
            results
                .iter()
                .all(|(runtime, tls)| std::ptr::eq(*runtime, results[0].0)
                    && std::ptr::eq(*tls, results[0].1)),
            "concurrent cold starts must share the one runtime and TLS config"
        );
        // No losing caller constructs its own runtime or TLS config.
        assert!(
            RUNTIME_CONSTRUCTS.load(std::sync::atomic::Ordering::SeqCst) <= 1,
            "concurrent cold starts must not construct the broker runtime more than once"
        );
        assert!(
            TLS_CONSTRUCTS.load(std::sync::atomic::Ordering::SeqCst) <= 1,
            "concurrent cold starts must not construct the broker TLS configuration more than once"
        );
        Ok(())
    }

    /// A failed cold-start build leaves the slot empty, so the next caller
    /// retries the bounded build instead of failing the broker for the
    /// process lifetime.
    #[test]
    fn a_failed_cold_start_build_is_retried_by_the_next_caller(
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let slot: std::sync::OnceLock<Arc<u8>> = std::sync::OnceLock::new();
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let first = build_shared(&slot, || {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err::<Arc<u8>, NetworkError>(NetworkError::CallClosed)
        });
        assert!(first.is_err());
        assert!(
            slot.get().is_none(),
            "a failed build must not fill the slot"
        );
        build_shared(&slot, || -> Result<Arc<u8>, NetworkError> {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Arc::new(1))
        })?;
        assert!(slot.get().is_some(), "the retry must fill the slot");
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the failed build and the retry must each invoke the builder once"
        );
        Ok(())
    }

    #[tokio::test]
    async fn exchange_dials_injected_pinned_dns_address_for_domain_host(
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let addr = listener.local_addr()?;
        let port = addr.port();
        let peer = std::thread::spawn(
            move || -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                let (mut stream, _) = listener.accept()?;
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                )?;
                Ok(())
            },
        );

        let url = url::Url::parse(&format!("http://pinned.example:{port}/ping"))?;
        let response = exchange_with_lookup(
            url,
            Method::GET,
            header::HeaderMap::new(),
            Vec::new(),
            1024,
            true,
            move |host, req_port| {
                if host == "pinned.example" && req_port == port {
                    Ok(vec![addr])
                } else {
                    Err(NetworkError::LookupFailed(std::io::Error::other(
                        "unexpected lookup",
                    )))
                }
            },
        )
        .await?;
        peer.join().map_err(|_| "peer thread panicked")??;
        assert_eq!(response["status"], 200);
        assert_eq!(response["body"], STANDARD.encode(b"ok"));
        Ok(())
    }
}
