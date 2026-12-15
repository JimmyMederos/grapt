//! Provider catalog, endpoint selection, live generation, limits, and model inventory.

pub(crate) mod capacity;
pub(crate) mod catalog;
pub(crate) mod endpoint {
    //! Endpoint selection at the product composition boundary.

    #[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
    pub(crate) enum ProviderEndpointError {
        #[cfg(feature = "loopback-provider-testkit")]
        #[error("loopback provider endpoint is not UTF-8")]
        NonUtf8Loopback,
        #[cfg(feature = "loopback-provider-testkit")]
        #[error("loopback provider endpoint must have exact bounded IPv4 loopback authority")]
        InvalidLoopbackAuthority,
    }

    pub enum LiveEndpoint {
        Production(grapt_provider::EndpointConfig),
        #[cfg(feature = "loopback-provider-testkit")]
        Loopback(grapt_provider::LoopbackBase),
    }

    /// Resolve the production endpoint at the composition edge. The loopback seam
    /// exists only under its named testkit feature; ordinary builds always return
    /// the provider's production endpoint policy.
    pub(crate) fn provider_endpoint() -> Result<LiveEndpoint, ProviderEndpointError> {
        #[cfg(feature = "loopback-provider-testkit")]
        if let Some(base) = std::env::var_os("GRAPT_LIVE_HEADLESS_LOOPBACK") {
            let base = base
                .into_string()
                .map_err(|_| ProviderEndpointError::NonUtf8Loopback)?;
            let base = grapt_provider::LoopbackBase::parse(&base)
                .map_err(|_| ProviderEndpointError::InvalidLoopbackAuthority)?;
            return Ok(LiveEndpoint::Loopback(base));
        }
        Ok(LiveEndpoint::Production(
            grapt_provider::EndpointConfig::new(),
        ))
    }
}
pub(crate) mod errors;
pub(crate) mod generation;
pub(crate) mod limits {
    use std::num::NonZeroUsize;
    use std::time::Duration;

    /// Product-owned, explicit resource policy for provider I/O.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ProductionProviderLimits {
        pub connect: Duration,
        pub response_head: Duration,
        pub active_attempts: NonZeroUsize,
        pub child_attempts: NonZeroUsize,
    }
}
pub(crate) mod model_inventory;
