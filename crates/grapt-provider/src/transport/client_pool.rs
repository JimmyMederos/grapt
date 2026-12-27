//! Account-scoped transport reuse.
//!
//! Copyright 2025 OpenAI. Modified by Grapt: one lazy client, keyed by account, credential
//! version and origin, instead of a route map. Credentials remain on requests.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use grapt_types::{AccountId, CredentialVersion};

use crate::codex::{CodexDeadlines, CodexError};
use crate::credential::{CredentialLease, CredentialPlacement};
use crate::route::ProviderEndpoint;

pub(super) use crate::transport::client::ClientFactory;

#[derive(PartialEq, Eq)]
struct Scope {
    account: AccountId,
    version: CredentialVersion,
    placement: CredentialPlacement,
    origin: String,
}

struct Entry {
    generation: u64,
    scope: Scope,
    client: reqwest::Client,
}

/// A pooled client paired with the cache generation that produced it.
pub(super) struct PooledClient {
    pub(super) generation: u64,
    pub(super) client: reqwest::Client,
}

/// Generation-guarded invalidation lease for one in-flight attempt phase.
///
/// While armed, dropping this guard evicts its exact generation from
/// [`ScopedClients`] so a later retry opens a fresh TCP/TLS/HTTP2 connection
/// instead of reusing a dead or stalled one. Disarm once the response completes
/// cleanly on a healthy connection.
pub(super) struct ConnectionLeaseGuard {
    clients: ScopedClients,
    generation: u64,
    armed: bool,
}

impl std::fmt::Debug for ConnectionLeaseGuard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConnectionLeaseGuard")
            .field("generation", &self.generation)
            .field("armed", &self.armed)
            .finish()
    }
}

impl ConnectionLeaseGuard {
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ConnectionLeaseGuard {
    fn drop(&mut self) {
        if self.armed {
            self.clients.invalidate_generation(self.generation);
        }
    }
}

/// One retained client per adapter. A changed identity drops the old pool;
/// clones held by already-staged attempts retain their original identity.
#[derive(Clone)]
pub(super) struct ScopedClients {
    factory: ClientFactory,
    deadlines: CodexDeadlines,
    entry: Arc<Mutex<Option<Entry>>>,
    next_generation: Arc<AtomicU64>,
}

impl ScopedClients {
    pub(super) fn new(factory: ClientFactory, deadlines: CodexDeadlines) -> Self {
        Self {
            factory,
            deadlines,
            entry: Arc::new(Mutex::new(None)),
            next_generation: Arc::new(AtomicU64::new(1)),
        }
    }

    pub(super) fn for_attempt(
        &self,
        lease: &CredentialLease,
        endpoint: &ProviderEndpoint,
    ) -> Result<PooledClient, CodexError> {
        let url = reqwest::Url::parse(&endpoint.url()).map_err(|_| CodexError::RequestBuild {
            reason: "the bound provider endpoint is invalid".to_owned(),
        })?;
        let scope = Scope {
            account: lease.account().clone(),
            version: lease.credential_version().clone(),
            placement: lease.placement(),
            origin: url.origin().ascii_serialization(),
        };
        let mut entry = self
            .entry
            .lock()
            .map_err(|_| CodexError::RegistryPoisoned)?;
        if let Some(existing) = entry.as_ref().filter(|existing| existing.scope == scope) {
            return Ok(PooledClient {
                generation: existing.generation,
                client: existing.client.clone(),
            });
        }
        // Drop first: even a failed replacement must not resurrect a previous
        // account's idle connections on the next attempt.
        *entry = None;
        let client = self.factory.build(self.deadlines)?;
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        *entry = Some(Entry {
            generation,
            scope,
            client: client.clone(),
        });
        Ok(PooledClient { generation, client })
    }

    pub(super) fn guard(&self, generation: u64) -> ConnectionLeaseGuard {
        ConnectionLeaseGuard {
            clients: self.clone(),
            generation,
            armed: true,
        }
    }

    /// A credential source refusal invalidates idle reuse. An in-flight
    /// response may finish, but no later attempt inherits this pool.
    pub(super) fn invalidate(&self) {
        self.clear_entry(None);
    }

    /// Evict the cached client only if it still matches `generation`, so a
    /// stale or cancelled attempt cannot clobber a newer healthy client.
    pub(super) fn invalidate_generation(&self, generation: u64) {
        self.clear_entry(Some(generation));
    }

    fn clear_entry(&self, expected_generation: Option<u64>) {
        let mut entry = match self.entry.lock() {
            Ok(entry) => entry,
            Err(poisoned) => poisoned.into_inner(),
        };
        if expected_generation.is_none_or(|expected| {
            entry
                .as_ref()
                .is_some_and(|existing| existing.generation == expected)
        }) {
            *entry = None;
        }
    }
}

impl ScopedClients {
    pub(super) fn uses_https_proxy(&self) -> bool {
        self.factory.uses_https_proxy()
    }

    pub(super) fn with_https_proxy(&self, proxy: Option<crate::HttpsProxy>) -> Self {
        Self::new(self.factory.clone().with_https_proxy(proxy), self.deadlines)
    }

    #[cfg(test)]
    pub(super) fn with_test_roots(&self, roots: Arc<rustls::RootCertStore>) -> Self {
        Self::new(self.factory.clone().with_test_roots(roots), self.deadlines)
    }
}
