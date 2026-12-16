//! Catalog and operator reads share the held, approved MCP connection.
use super::{
    ChannelError, HeldIo, LiveIo, McpRegistry, McpTimeouts, ServerEntry, MAX_QUEUED_CALLERS,
};
use crate::{
    content::{self, CatalogKind, ContentCatalog},
    McpBounds, McpProtocolError,
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

pub struct ContentServer {
    pub name: String,
    io: Arc<HeldIo<LiveIo>>,
    bounds: McpBounds,
    timeouts: McpTimeouts,
    pub prompts: bool,
    pub resources: bool,
    pub subscribes: bool,
    emitter: Option<Arc<super::catalog_events::Emitter>>,
    key: String,
}

impl std::fmt::Debug for ContentServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContentServer")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl McpRegistry {
    pub async fn content_servers(
        &self,
        key: &str,
        directory: &str,
        declared: &BTreeMap<String, super::Declaration>,
    ) -> Vec<(String, Result<ContentServer, ContentUnavailable>)> {
        self.with_status_at(key, directory, declared, |entries| {
            entries
                .iter()
                .filter_map(|(name, entry)| {
                    let server = match entry {
                        ServerEntry::Disabled => return None,
                        ServerEntry::Live(live)
                            if live.observed_unusable().is_none() && !live.io.is_retired() =>
                        {
                            Ok(ContentServer {
                                name: name.clone(),
                                emitter: self.catalog_emitter.clone(),
                                key: key.into(),
                                io: Arc::clone(&live.io),
                                bounds: self.bounds,
                                timeouts: live.timeouts,
                                prompts: live.identity().advertises_prompts(),
                                resources: live.identity().advertises_resources(),
                                subscribes: live.identity().subscribes_resources(),
                            })
                        }
                        _ => Err(ContentUnavailable {
                            server: name.escape_debug().to_string(),
                            status: entry.status_label(),
                            detail: entry.detail(),
                        }),
                    };
                    Some((name.clone(), server))
                })
                .collect()
        })
        .await
    }
}

impl ContentServer {
    pub async fn subscribe(
        &self,
        session: &grapt_types::SessionId,
        uri: &str,
    ) -> Result<super::subscriptions::Interest, ContentError> {
        if !self.subscribes {
            return Err(ContentError::SubscriptionsUnsupported);
        }
        let _ticket = self
            .io
            .enqueue(MAX_QUEUED_CALLERS)
            .ok_or(ContentError::QueueFull)?;
        let due = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut io = tokio::time::timeout_at(due, self.io.io().lock())
            .await
            .map_err(ContentError::SubscriptionQueueTimeout)?;
        self.usable()?;
        let interest = self.io.resources.reserve(session, uri)?;
        if !self.io.resources.subscribed(uri) {
            let request =
                content::subscription_request(io.channel.sequence(), self.bounds, uri, true)?;
            self.io.resources.confirm(uri);
            let result = tokio::select! {
                _ = self.io.retired() => return Err(ContentError::SubscriptionRetired),
                result = io.channel.exchange(request, due.saturating_duration_since(tokio::time::Instant::now())) => result,
            };
            let result = match result {
                Ok(result) => result,
                Err(
                    error @ (ChannelError::Protocol(McpProtocolError::ServerError { .. })
                    | ChannelError::UrlElicitationRequired(_)
                    | ChannelError::CredentialStorageUnavailable),
                ) => {
                    // A rejected subscription leaves the shared connection and other watches intact.
                    self.io.resources.removed(uri);
                    return Err(self.failure(error));
                }
                Err(error) => {
                    self.io.retire();
                    return Err(self.failure(error));
                }
            };
            if !result.is_object() {
                self.io.retire();
                return Err(ContentError::InvalidSubscriptionAck);
            }
        }
        self.usable()?;
        Ok(interest)
    }
    pub fn changed(&self) {
        if let Some(emitter) = &self.emitter {
            emitter.resource_changed(&self.key);
        }
    }
    pub fn unpin(&self, session: &grapt_types::SessionId, uri: &str) {
        self.io.resources.release(session, uri);
    }
    pub fn resource_revision(&self, uri: &str) -> u64 {
        self.io.resources.revision(uri)
    }
    pub async fn catalog(&self, kind: CatalogKind) -> Result<Vec<Value>, ContentError> {
        if kind == CatalogKind::Prompts && !self.prompts
            || kind != CatalogKind::Prompts && !self.resources
        {
            return Ok(Vec::new());
        }
        let budget = self.timeouts.catalog.min(Duration::from_secs(10));
        let due = tokio::time::Instant::now() + budget;
        let _ticket = self
            .io
            .enqueue(MAX_QUEUED_CALLERS)
            .ok_or(ContentError::QueueFull)?;
        let mut io = tokio::time::timeout_at(due, self.io.io().lock())
            .await
            .map_err(ContentError::CatalogQueueTimeout)?;
        self.usable()?;
        if let Some(signal) = io.channel.catalog_signal() {
            signal.clear(kind);
        }
        let mut catalog = ContentCatalog::new(kind, self.bounds);
        loop {
            let request =
                content::list_request(io.channel.sequence(), self.bounds, kind, catalog.cursor())?;
            let result = tokio::select! {
                _ = self.io.retired() => return Err(ContentError::DiscoveryRetired),
                result = io.channel.exchange(request, due.saturating_duration_since(tokio::time::Instant::now())) => result,
            };
            let result = match result {
                // Templates are optional; only an explicit method refusal means absent.
                Err(ChannelError::Protocol(McpProtocolError::ServerError {
                    code: -32601, ..
                })) if kind == CatalogKind::Templates => json!({"resourceTemplates":[]}),
                Err(error) => return Err(self.failure(error)),
                Ok(result) => result,
            };
            if catalog.accept_page(&result)? {
                self.usable()?;
                return Ok(catalog.finish()?);
            }
        }
    }

    pub async fn prompt(
        &self,
        name: &str,
        arguments: &BTreeMap<String, String>,
    ) -> Result<Value, ContentError> {
        if !self.prompts {
            return Err(ContentError::PromptsUnsupported);
        }
        self.read(Some((name, arguments)), None).await
    }
    pub async fn resource(&self, uri: &str) -> Result<Value, ContentError> {
        if !self.resources {
            return Err(ContentError::ResourcesUnsupported);
        }
        self.read(None, Some(uri)).await
    }
    async fn read(
        &self,
        prompt: Option<(&str, &BTreeMap<String, String>)>,
        uri: Option<&str>,
    ) -> Result<Value, ContentError> {
        let due = tokio::time::Instant::now() + self.timeouts.execution;
        let _ticket = self
            .io
            .enqueue(MAX_QUEUED_CALLERS)
            .ok_or(ContentError::QueueFull)?;
        let mut io = tokio::time::timeout_at(due, self.io.io().lock())
            .await
            .map_err(ContentError::ReadQueueTimeout)?;
        self.usable()?;
        let request = match (prompt, uri) {
            (Some((name, arguments)), None) => {
                content::prompt_request(io.channel.sequence(), self.bounds, name, arguments)
            }
            (None, Some(uri)) => content::resource_request(io.channel.sequence(), self.bounds, uri),
            _ => return Err(ContentError::InvalidOperation),
        }?;
        let result = tokio::select! {
            _ = self.io.retired() => return Err(ContentError::ReadRetired),
            result = io.channel.exchange(request, due.saturating_duration_since(tokio::time::Instant::now())) => result,
        }.map_err(|e| self.failure(e))?;
        self.usable()?;
        Ok(result)
    }
    fn usable(&self) -> Result<(), ContentError> {
        if self.io.is_retired() || self.io.observed_unusable().is_some() {
            Err(ContentError::ConnectionUnusable)
        } else {
            Ok(())
        }
    }
    fn failure(&self, error: ChannelError) -> ContentError {
        use crate::session::Unusable;
        let observed = match &error {
            ChannelError::TimedOut => Some(Unusable::TimedOut),
            ChannelError::Disconnected(_) | ChannelError::CancelAtDeadline(_) => {
                Some(Unusable::Disconnected)
            }
            ChannelError::Protocol(_)
            | ChannelError::CancelNotification(_)
            | ChannelError::RootsNotification(_) => Some(Unusable::Failed(error.to_string())),
            ChannelError::UrlElicitationRequired(_)
            | ChannelError::CredentialStorageUnavailable => None,
        };
        if let Some(observed) = observed {
            self.io.observe(observed);
        }
        ContentError::Exchange {
            server: self.name.escape_debug().to_string(),
            source: Box::new(error),
        }
    }
}

pub fn prompt_command_name(server: &str, prompt: &str) -> String {
    format!(
        "mcp__{}__{}",
        super::publication::sanitize_name(server),
        super::publication::sanitize_name(prompt)
    )
}

#[derive(Debug, thiserror::Error)]
#[error("MCP {server} is {status}: {detail}")]
pub struct ContentUnavailable {
    server: String,
    status: &'static str,
    detail: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ContentError {
    #[error("MCP read queue is full")]
    QueueFull,
    #[error("MCP subscription waited past its deadline")]
    SubscriptionQueueTimeout(#[source] tokio::time::error::Elapsed),
    #[error("MCP catalog waited past its deadline")]
    CatalogQueueTimeout(#[source] tokio::time::error::Elapsed),
    #[error("MCP content read waited past its deadline")]
    ReadQueueTimeout(#[source] tokio::time::error::Elapsed),
    #[error("Server does not support resource subscriptions")]
    SubscriptionsUnsupported,
    #[error("MCP connection changed during subscription; retry")]
    SubscriptionRetired,
    #[error("MCP resource subscription returned an invalid acknowledgement")]
    InvalidSubscriptionAck,
    #[error("MCP connection changed during discovery; retry")]
    DiscoveryRetired,
    #[error("Server did not advertise prompts")]
    PromptsUnsupported,
    #[error("Server did not advertise resources")]
    ResourcesUnsupported,
    #[error("MCP content operation is invalid")]
    InvalidOperation,
    #[error("MCP connection changed during the read; content discarded")]
    ReadRetired,
    #[error("MCP connection is no longer usable; reconnect and retry")]
    ConnectionUnusable,
    #[error("{0}")]
    Protocol(#[from] McpProtocolError),
    #[error("{0}")]
    Subscription(#[from] super::subscriptions::SubscriptionError),
    #[error("{server}: {}", exchange_detail(.source))]
    Exchange {
        server: String,
        #[source]
        source: Box<ChannelError>,
    },
}

fn exchange_detail(error: &ChannelError) -> &dyn std::fmt::Display {
    match error {
        ChannelError::TimedOut => &"MCP read exceeded its deadline",
        ChannelError::Disconnected(_) | ChannelError::CancelAtDeadline(_) => {
            &"MCP server disconnected during the read"
        }
        ChannelError::Protocol(_)
        | ChannelError::UrlElicitationRequired(_)
        | ChannelError::CancelNotification(_)
        | ChannelError::RootsNotification(_)
        | ChannelError::CredentialStorageUnavailable => error,
    }
}
