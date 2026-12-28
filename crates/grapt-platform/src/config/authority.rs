//! Live target-issuance authority methods on [`ProviderTargetAuthority`].
use super::*;

impl ProviderTargetAuthority {
    /// The profile's validated fallback order for this provider publication.
    pub fn fallback_chain(&self) -> &grapt_config::fallback::FallbackChain {
        &self.catalog.fallback_chain
    }

    pub fn request_overrides(&self) -> grapt_config::request_policy::RequestOverrides {
        self.catalog.request_overrides
    }

    pub fn service_tier(&self) -> Option<grapt_config::service_tier::ServiceTier> {
        self.catalog.service_tier
    }

    /// The catalog effort inherited by the primary model when a session names
    /// none. This is a read-only fact; it issues no target or selection.
    pub fn default_effort(&self) -> Option<ModelVariantId> {
        self.catalog
            .default_variant(self.catalog.provider(), &self.catalog.model)
    }

    /// Non-secret account labels from the bounded, published connection catalog.
    pub fn accounts(&self) -> impl Iterator<Item = (&ProviderId, &AccountId)> {
        self.catalog
            .accounts()
            .map(|account| (&account.provider, &account.routing.account))
    }

    /// Non-secret environment names read by this loaded provider catalog.
    /// Child-process adapters must omit these even if a config file is edited.
    pub fn credential_environment_names(&self) -> impl Iterator<Item = &str> {
        self.catalog
            .accounts()
            .filter_map(|account| account.credential_environment.as_deref())
    }

    pub fn inventory(&self) -> Option<Arc<crate::ModelInventory>> {
        self.catalog.inventory.as_ref().map(Arc::clone)
    }

    /// Selection chooses a row from the already published catalog. It cannot
    /// manufacture provider, account, route or credential authority.
    ///
    /// The selected provider names WHICH configured connection issues the
    /// target, so its route, account, credential version and policy come from
    /// that account. A provider with no configured account is refused by name;
    /// it never falls back to the primary connection, because serving one
    /// provider's selection through another account is precisely the silent
    /// cross-model swap the attempt law forbids.
    pub fn issue_selected(
        &self,
        provider: &ProviderId,
        model: &ModelId,
        variant: Option<&ModelVariantId>,
    ) -> Result<ResolvedModelTarget, ConfigPublicationError> {
        let account = self.catalog.account_for(provider).ok_or_else(|| {
            ConfigPublicationError::UnconfiguredProvider(provider.as_str().to_owned())
        })?;
        let default = variant
            .is_none()
            .then(|| self.catalog.default_variant(provider, model))
            .flatten();
        self.registry
            .issue(
                provider,
                model,
                variant.or(default.as_ref()),
                account.routing.clone(),
            )
            .map_err(ConfigPublicationError::Issuance)
    }
    pub fn provider(&self) -> &ProviderId {
        self.catalog.provider()
    }

    pub fn model(&self) -> &ModelId {
        &self.catalog.model
    }

    /// The protocol family of the primary connection. Use
    /// [`protocol_family_for`](Self::protocol_family_for) when a selection has
    /// already named a provider.
    pub fn protocol_family(&self) -> ProtocolFamily {
        self.protocol_family
    }

    /// The protocol family the named provider is actually reached over, or
    /// `None` when it has no configured account.
    pub fn protocol_family_for(&self, provider: &ProviderId) -> Option<ProtocolFamily> {
        self.catalog
            .account_for(provider)
            .map(|account| account.protocol_family)
    }

    /// The IBM project retained by this connection's published generation.
    pub fn watsonx_project_for(
        &self,
        provider: &ProviderId,
    ) -> Option<&grapt_types::WatsonxProjectId> {
        self.catalog
            .account_for(provider)
            .and_then(|account| account.watsonx_project.as_ref())
    }

    /// The configured endpoint base; absent accounts and family defaults return None.
    pub fn endpoint_for(&self, provider: &ProviderId) -> Option<&str> {
        self.catalog
            .account_for(provider)
            .and_then(|account| account.endpoint.as_deref())
    }
    /// Explicit opt-in for an OpenAI-compatible endpoint that accepts the
    /// OpenAI service tier field; the opener also recognizes official OpenAI.
    pub fn supports_service_tier_for(&self, provider: &ProviderId) -> bool {
        self.catalog
            .account_for(provider)
            .is_some_and(|account| account.supports_service_tier)
    }

    pub fn cloudflare_for(
        &self,
        provider: &ProviderId,
    ) -> Option<&grapt_types::cloudflare::CloudflareGatewayScope> {
        self.catalog
            .account_for(provider)
            .and_then(|account| account.credential_format.cloudflare())
    }

    pub fn messages_auth_for(&self, provider: &ProviderId) -> grapt_provider::MessagesAuthMode {
        match self
            .catalog
            .account_for(provider)
            .map(|account| &account.credential_format)
        {
            Some(grapt_connections::store::CredentialFormat::MessagesBearer { .. }) => {
                grapt_provider::MessagesAuthMode::Bearer
            }
            _ => grapt_provider::MessagesAuthMode::ApiKey,
        }
    }

    pub fn compatible_reasoning_replay_for(
        &self,
        provider: &ProviderId,
        model: &ModelId,
    ) -> grapt_provider::CompatibleReasoningReplay {
        let inventory = self.inventory();
        let record = inventory.as_ref().and_then(|inventory| {
            inventory
                .available()
                .iter()
                .find(|row| row.provider() == provider && row.id() == model)
                .map(crate::ConnectedModel::metadata)
        });
        if self.catalog.account_for(provider).is_some_and(|account| {
            account.protocol_family == ProtocolFamily::OpenAiCompatible
                && grapt_connections::catalog::replays_reasoning_content(
                    &account.catalog_provider,
                    record,
                )
        }) {
            grapt_provider::CompatibleReasoningReplay::ReasoningContent
        } else {
            grapt_provider::CompatibleReasoningReplay::None
        }
    }

    /// A self-hosted compatible server bounds output by the context it has
    /// left, so a fixed `max_tokens` could only cut a long reasoning turn short.
    /// A custom endpoint counts only over plain HTTP; a hosted HTTPS gateway
    /// keeps the output and cost bound.
    pub fn compatible_output_is_server_bounded(&self, provider: &ProviderId) -> bool {
        self.catalog.account_for(provider).is_some_and(|account| {
            account.protocol_family == ProtocolFamily::OpenAiCompatible
                && grapt_connections::catalog::self_hosted(&account.catalog_provider)
                && (account.catalog_provider.as_str() != "custom"
                    || account
                        .endpoint
                        .as_deref()
                        .is_some_and(|base| base.starts_with("http://")))
        })
    }

    /// Catalogue identity survives credential aliases and endpoint overrides.
    pub fn compatible_protocol_for(
        &self,
        provider: &ProviderId,
    ) -> Option<grapt_provider::CompatibleProtocol> {
        self.catalog
            .account_for(provider)
            .map(|account| match account.catalog_provider.as_str() {
                "groq" => grapt_provider::CompatibleProtocol::Groq,
                id if grapt_connections::catalog::endpoint_provider(id)
                    .is_some_and(|row| row.completion_tokens) =>
                {
                    grapt_provider::CompatibleProtocol::CompletionTokens
                }
                _ => grapt_provider::CompatibleProtocol::OpenAi,
            })
    }

    pub fn route(&self) -> &ModelRouteId {
        &self.catalog.routing().route
    }

    /// Mint a fresh, non-cloneable target for one physical attempt.
    pub fn issue(&self) -> Result<ResolvedModelTarget, ConfigPublicationError> {
        issue(&self.registry, &self.catalog)
    }
}
