//! The published tool that serves `stateengine_resume`, and whether its
//! schema is one this resume speaks.
use serde_json::Value;

use super::{diagnostic, protocol, ContinuityUnavailable, LaunchIdentity, ResumeContext};

impl ResumeContext {
    /// The resume route's launch and its input schema. A missing route is
    /// the server's outage when its configuration or launch says so, and
    /// otherwise a broken contract.
    pub(super) async fn resume_route(
        &self,
    ) -> Result<(LaunchIdentity, Value), ContinuityUnavailable> {
        use ContinuityUnavailable as E;
        let route = self.published.routes.iter().find(|(_, route)| {
            route.server == "stateengine" && route.tool.as_str() == "stateengine_resume"
        });
        let Some((name, route)) = route else {
            return Err(self.missing_route().await);
        };
        let definition = self
            .published
            .definitions
            .iter()
            .find(|definition| &definition.name == name)
            .ok_or(E::Contract)?;
        let schema: Value =
            serde_json::from_str(&definition.input_schema).map_err(|_| E::Contract)?;
        if !protocol::accepts_since(&schema)
            || schema
                .pointer("/properties/byte_budget/type")
                .and_then(Value::as_str)
                != Some("integer")
        {
            return Err(E::Contract);
        }
        Ok((route.launch.clone(), schema))
    }

    async fn missing_route(&self) -> ContinuityUnavailable {
        use ContinuityUnavailable as E;
        if self
            .published
            .blocked_servers
            .iter()
            .any(|name| name == "stateengine")
        {
            let reason = grapt_session::execution::StateEngineServerFailure::ConfigurationBlocked;
            diagnostic::report(
                &self.session,
                "stateengine_resume",
                "configuration-blocked",
                reason.reason(),
                &[],
            );
            return E::ServerUnavailable(reason);
        }
        if let Some((reason, detail)) = self
            .mcp
            .server_unavailable(&self.location, "stateengine")
            .await
        {
            diagnostic::report(
                &self.session,
                "stateengine_resume",
                "server-unavailable",
                &detail,
                &[],
            );
            return E::ServerUnavailable(reason);
        }
        E::Contract
    }
}
