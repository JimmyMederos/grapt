// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// bb64b894fd67158be0f874872e6d7bfe717e7368. Modified for location-scoped live
// refresh hints.
//! Catalog change events: the live hint a client refreshes an MCP catalog or
//! resource on, scoped by a digest of the registry key.
use super::sink::{CatalogChange, McpEventSink};
use grapt_types::{ClockAuthority, EventId, IdAuthority};
use std::sync::Arc;

pub(crate) struct Emitter {
    ids: Arc<grapt_store::OsRandomIds>,
    clock: Arc<grapt_store::SystemClock>,
    sink: Arc<dyn McpEventSink>,
}
impl std::fmt::Debug for Emitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("McpCatalogEmitter")
    }
}
impl Emitter {
    pub(crate) fn new(
        ids: Arc<grapt_store::OsRandomIds>,
        clock: Arc<grapt_store::SystemClock>,
        sink: Arc<dyn McpEventSink>,
    ) -> Arc<Self> {
        Arc::new(Self { ids, clock, sink })
    }
    pub(crate) fn emit(&self, location: &str) {
        self.emit_kind(location, false);
    }
    pub(crate) fn resource_changed(&self, location: &str) {
        self.emit_kind(location, true);
    }
    fn emit_kind(&self, location: &str, resource: bool) {
        let Ok(event) = format!("evt_{}", self.ids.mint().as_str()).parse::<EventId>() else {
            return;
        };
        self.sink.catalog_changed(CatalogChange {
            event,
            created_ms: self.clock.now().as_millis(),
            scope: scope(location),
            resource,
        });
    }
}

/// The scope a catalog change names: a digest of the registry key, so the
/// event never carries the location itself.
pub fn scope(registry_key: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, registry_key.as_bytes())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
