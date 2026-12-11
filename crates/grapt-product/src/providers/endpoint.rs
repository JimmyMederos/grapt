//! Endpoint selection at the product composition boundary.
pub enum LiveEndpoint {
    Production(grapt_provider::EndpointConfig),
    #[cfg(feature = "loopback-provider-testkit")]
    Loopback(grapt_provider::LoopbackBase),
}

/// Resolve the production endpoint at the composition edge. The loopback seam
/// exists only under its named testkit feature; ordinary builds always return
/// the provider's production endpoint policy.
pub(crate) fn provider_endpoint() -> Result<LiveEndpoint, String> {
    #[cfg(feature = "loopback-provider-testkit")]
    if let Some(base) = std::env::var_os("GRAPT_LIVE_HEADLESS_LOOPBACK") {
        let base = base
            .into_string()
            .map_err(|_| "loopback provider endpoint is not UTF-8".to_owned())?;
        let base = grapt_provider::LoopbackBase::parse(&base).map_err(|_| {
            "loopback provider endpoint must have exact bounded IPv4 loopback authority".to_owned()
        })?;
        return Ok(LiveEndpoint::Loopback(base));
    }
    Ok(LiveEndpoint::Production(
        grapt_provider::EndpointConfig::new(),
    ))
}
