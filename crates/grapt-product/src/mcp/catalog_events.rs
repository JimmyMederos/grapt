// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// bb64b894fd67158be0f874872e6d7bfe717e7368. Modified for location-scoped live
// refresh hints.
//! Catalog change events: the live hint a client refreshes an MCP catalog or
//! resource on, scoped by a digest of the registry key.
use grapt_api::{
    wire::{BoundedString, DogfoodEvent, FiniteF64, LiveEvent, McpCatalogChangedData, WireId},
    DogfoodEventHub,
};
use grapt_types::{ClockAuthority, EventId, IdAuthority};
use std::sync::Arc;

pub(crate) struct Emitter {
    ids: Arc<grapt_store::OsRandomIds>,
    clock: Arc<grapt_store::SystemClock>,
    hub: Arc<DogfoodEventHub>,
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
        hub: Arc<DogfoodEventHub>,
    ) -> Arc<Self> {
        Arc::new(Self { ids, clock, hub })
    }
    pub(crate) fn emit(&self, location: &str) {
        self.emit_kind(location, false);
    }
    pub(crate) fn resource_changed(&self, location: &str) {
        self.emit_kind(location, true);
    }
    fn emit_kind(&self, location: &str, resource: bool) {
        let Some(event) = (|| {
            let scope = BoundedString::try_new(scope(location)).ok()?;
            let id = WireId::<EventId>::parse(format!("evt_{}", self.ids.mint().as_str()))?;
            let created = FiniteF64::try_new(self.clock.now().as_millis() as f64).ok()?;
            let event = LiveEvent::new(id, created, McpCatalogChangedData { scope });
            Some(if resource {
                DogfoodEvent::McpResourceChanged(event)
            } else {
                DogfoodEvent::McpCatalogChanged(event)
            })
        })() else {
            return;
        };
        if let Err(error) = self.hub.publish(&event) {
            crate::diagnostics::report(format!("MCP catalog refresh hint unavailable: {error}"));
        }
    }
}

/// The scope a catalog change names: a digest of the registry key, so the
/// event never carries the location itself.
pub(crate) fn scope(registry_key: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, registry_key.as_bytes())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
