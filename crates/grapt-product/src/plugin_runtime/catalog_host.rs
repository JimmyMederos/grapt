//! The plugin runtime as the catalogs' host: the profile their sources head
//! from, and the transform each catalog domain passes through.

use std::path::Path;
use std::sync::Arc;

use grapt_plugin::CallAuthority;
use serde_json::Value;

use super::{OnCallbackFailure, PluginRuntime, PluginRuntimeError};
use crate::catalogs::CatalogHost;

impl PluginRuntime {
    /// The current plugins' transform of `value` for `domain`. A failing
    /// callback is skipped, never fatal: a broken plugin cannot take a
    /// catalog away.
    pub(crate) async fn transform_current(
        self: &Arc<Self>,
        domain: &str,
        value: Value,
    ) -> Result<Value, PluginRuntimeError> {
        let Some(generation) = self.generation() else {
            return Ok(value);
        };
        self.apply_callbacks(
            (&generation, domain, "transform"),
            value.clone(),
            CallAuthority::Unscoped,
            OnCallbackFailure::Skip,
        )
        .await
        .map(|transformed| transformed.unwrap_or(value))
    }
}

impl CatalogHost for Arc<PluginRuntime> {
    type Error = PluginRuntimeError;

    fn service_root(&self) -> &Path {
        PluginRuntime::service_root(self)
    }

    fn is_ephemeral_runtime(&self) -> bool {
        PluginRuntime::is_ephemeral_runtime(self)
    }

    async fn transform(&self, domain: &'static str, draft: Value) -> Result<Value, Self::Error> {
        self.transform_current(domain, draft).await
    }
}
