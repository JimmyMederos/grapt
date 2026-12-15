//! Synchronous install and generation publication, after network validation.
use super::*;
use grapt_connections::store::{
    next_key_files, AuthMethod, Connection, CredentialFormat, DefaultModel,
};
use grapt_types::{
    AccountId, CredentialVersion, IdAuthority, ModelId, ModelRouteId, PolicyVersion, ProviderId,
};

#[derive(Debug, thiserror::Error)]
pub(super) enum ConnectionIdError {
    #[error("custom connection limit reached; disconnect one first")]
    CustomLimitReached,
    #[error("key connection identity is already used by another integration")]
    IdentityInUse,
    #[error("invalid key connection identity")]
    InvalidIdentity,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum PublishGenerationError {
    #[error("{0}")]
    SlotInstall(&'static str),
    #[error("provider activation owner is unavailable")]
    ActivationOwnerUnavailable,
    #[error("service stopped during provider activation")]
    ServiceStopped,
}

pub(super) fn connection_id(
    records: Option<&Connections>,
    provider: KeyProvider,
    target: Option<&str>,
) -> Result<ProviderId, ConnectionIdError> {
    let stem = provider.connection_stem();
    let occupied = records.and_then(|records| {
        records
            .connections
            .iter()
            .find(|record| record.id.as_str() == stem)
    });
    let id = if let Some(target) = target {
        target.into()
    } else if provider.id() == "custom" {
        (1..=grapt_connections::store::CONNECTION_CAP)
            .map(|index| {
                if index == 1 {
                    "custom".into()
                } else {
                    format!("custom-{index}")
                }
            })
            .find(|id: &String| {
                records.is_none_or(|records| {
                    records
                        .connections
                        .iter()
                        .all(|record| record.id.as_str() != id)
                })
            })
            .ok_or(ConnectionIdError::CustomLimitReached)?
    } else if occupied.is_some_and(|record| {
        record.family != provider.family() || record.catalog_provider.as_str() != provider.id()
    }) {
        format!("{stem}-key")
    } else {
        stem
    };
    if records.is_some_and(|records| {
        records.connections.iter().any(|record| {
            record.id.as_str() == id
                && (record.family != provider.family()
                    || record.catalog_provider.as_str() != provider.id())
        })
    }) {
        return Err(ConnectionIdError::IdentityInUse);
    }
    ProviderId::new(id).ok_or(ConnectionIdError::InvalidIdentity)
}

pub(super) struct KeyInstallRequest<'a> {
    pub(super) provider: KeyProvider,
    pub(super) base: &'a str,
    pub(super) label: String,
    pub(super) before: Option<Connections>,
    pub(super) source: KeySource,
    pub(super) connection: ProviderId,
}

pub(super) enum KeySource {
    Vault(grapt_login::key::VerifiedKey),
    Environment {
        name: String,
        verified: grapt_login::key::VerifiedKey,
    },
}

pub(super) enum Prepared {
    Pending,
    First(Arc<ServerApplication>, crate::prompt_driver::PromptDriver),
    Update(
        Arc<ServerApplication>,
        crate::providers::generation::Generation,
    ),
}

/// Where a verified key's secret comes from. It fixes the connection's
/// method, account and stored credential format.
#[derive(Clone, Copy)]
enum KeyKind {
    AzureCli,
    GoogleAdc,
    AwsChain,
    Key,
}

impl KeyKind {
    fn of(secret: &grapt_login::vault::VaultSecret) -> Self {
        match secret.expose() {
            grapt_login::vault::CredentialView::AzureCli => Self::AzureCli,
            grapt_login::vault::CredentialView::VertexAdc => Self::GoogleAdc,
            grapt_login::vault::CredentialView::AwsChain(_) => Self::AwsChain,
            _ => Self::Key,
        }
    }

    fn method(self) -> AuthMethod {
        match self {
            Self::AzureCli => AuthMethod::AzureCli,
            Self::GoogleAdc => AuthMethod::GoogleAdc,
            Self::AwsChain => AuthMethod::AwsChain,
            Self::Key => AuthMethod::Key,
        }
    }

    fn account(self) -> &'static str {
        match self {
            Self::AzureCli => "azure-cli",
            Self::GoogleAdc => "google-adc",
            Self::AwsChain => "aws-chain",
            Self::Key => "api-key",
        }
    }

    /// The stored format: ambient credentials first, then an environment
    /// key, a Cloudflare gateway, a Messages bearer, else a vaulted key.
    fn format(
        self,
        binding: &grapt_login::vault::DestinationBinding,
        environment: bool,
        cloudflare: Option<grapt_types::cloudflare::CloudflareGatewayScope>,
        messages_destination: Option<grapt_login::vault::MessagesDestination>,
    ) -> CredentialFormat {
        match self {
            Self::AzureCli => CredentialFormat::AzureCli {
                binding: binding.clone(),
            },
            Self::GoogleAdc => CredentialFormat::GoogleAdc {
                binding: binding.clone(),
            },
            Self::AwsChain => CredentialFormat::AwsChain {
                binding: binding.clone(),
            },
            Self::Key if environment => CredentialFormat::LegacyFile,
            Self::Key => {
                if let Some(scope) = cloudflare {
                    CredentialFormat::CloudflareGateway {
                        binding: binding.clone(),
                        scope,
                    }
                } else if let Some(destination) = messages_destination {
                    CredentialFormat::MessagesBearer {
                        binding: binding.clone(),
                        destination,
                    }
                } else {
                    CredentialFormat::Vault {
                        binding: binding.clone(),
                    }
                }
            }
        }
    }
}

/// A bearer key for a Messages provider is bound to its parsed endpoint.
fn messages_destination(
    provider: KeyProvider,
    base: &str,
) -> Result<Option<grapt_login::vault::MessagesDestination>, InstallRefusal> {
    (provider.family() == grapt_connections::store::Family::AnthropicMessages
        && provider.placement() == grapt_login::key::KeyPlacement::Bearer)
        .then(|| grapt_login::vault::MessagesDestination::parse(base))
        .transpose()
        .map_err(|_| InstallRefusal::InvalidMessagesEndpoint)
}

/// Replace the connection with the same identity, else add it.
fn replace_or_add(records: &mut Connections, proposed: Connection) {
    if let Some(existing) = records
        .connections
        .iter_mut()
        .find(|record| record.id == proposed.id)
    {
        *existing = proposed;
    } else {
        records.connections.push(proposed);
    }
}

/// Why the default model for a connection could not be chosen or kept. Every
/// diagnostic is exact, and a catalog or inventory refusal stays reachable
/// through [`std::error::Error::source`] instead of being folded into the
/// message at this boundary.
#[derive(Debug, thiserror::Error)]
pub(super) enum SelectionRefusal {
    #[error("{0}")]
    Diagnostic(&'static str),
    #[error("{0}")]
    Catalog(#[source] grapt_connections::catalog::CatalogError),
    #[error("{0}")]
    Inventory(#[source] grapt_platform::InventoryError),
}

/// Why installing a verified connection was refused. The selection refusal
/// keeps its typed catalog/inventory causes through the worker; the wire DTO
/// boundary is the only place either is rendered. Every other refusal
/// arrives here already rendered at its point of failure.
#[derive(Debug, thiserror::Error)]
pub(super) enum InstallRefusal {
    #[error("{0}")]
    Selection(#[from] SelectionRefusal),
    #[error("{0}")]
    ConnectionId(#[from] ConnectionIdError),
    #[error("invalid Messages endpoint")]
    InvalidMessagesEndpoint,
    #[error("{0}")]
    Publish(#[from] PublishGenerationError),
    #[error("{0}")]
    Diagnostic(String),
}

impl From<&'static str> for InstallRefusal {
    fn from(message: &'static str) -> Self {
        Self::Diagnostic(message.to_owned())
    }
}

impl From<String> for InstallRefusal {
    fn from(message: String) -> Self {
        Self::Diagnostic(message)
    }
}

impl ConnectionSetup {
    /// Make `model` the default for a first connection. A reconnect keeps the
    /// chosen model only while it still runs here, and its variant only while
    /// the new listing offers it.
    fn select_default_model(
        &self,
        records: &mut Connections,
        connection: &ProviderId,
        provider: KeyProvider,
        listing: &[u8],
        model: String,
    ) -> Result<(), SelectionRefusal> {
        if records.connections.len() == 1 && records.default_model.is_none() {
            records.default_model = Some(DefaultModel {
                provider: connection.clone(),
                model: ModelId::new(&model)
                    .ok_or(SelectionRefusal::Diagnostic("invalid default model"))?,
                variant: None,
            });
        } else if let Some(selected) = records
            .default_model
            .as_mut()
            .filter(|selected| selected.provider == *connection)
        {
            if !provider
                .runs(listing, selected.model.as_str())
                .map_err(SelectionRefusal::Catalog)?
            {
                selected.model = ModelId::new(model)
                    .ok_or(SelectionRefusal::Diagnostic("invalid replacement model"))?;
                selected.variant = None;
            } else if let Some(variant) = &selected.variant {
                let catalog = grapt_platform::catalog_model(
                    &self.root,
                    provider.id(),
                    selected.model.as_str(),
                )
                .map_err(SelectionRefusal::Inventory)?;
                if !offers_variant(
                    provider,
                    listing,
                    selected.model.as_str(),
                    variant,
                    catalog.as_ref(),
                )? {
                    selected.variant = None;
                }
            }
        }
        Ok(())
    }

    pub(super) fn install(
        &self,
        KeyInstallRequest {
            provider,
            base,
            label,
            before,
            source,
            connection,
        }: KeyInstallRequest<'_>,
    ) -> Result<(), InstallRefusal> {
        let _protection = grapt_login::profile_security::ProtectionBatch::begin()
            .map_err(|_| "profile protection is unavailable")?;
        let _mutation = self
            .mutation
            .try_lock()
            .map_err(|_| "connections are being changed; retry shortly")?;
        let mut store = Store::open(&self.root).map_err(|error| error.to_string())?;
        let current = store.load().map_err(|error| error.to_string())?;
        if current != before {
            return Err("connections changed while the key was checked; retry".into());
        }
        let mut records = current
            .clone()
            .ok_or("connection metadata must be initialized before connecting")?;
        let connection = connection_id(Some(&records), provider, Some(connection.as_str()))?;
        let (verified, environment) = match source {
            KeySource::Vault(verified) => (verified, None),
            KeySource::Environment { name, verified } => (verified, Some(name)),
        };
        let cloudflare = verified.cloudflare().cloned();
        let watsonx_project = verified.watsonx_project().cloned();
        let (secret, binding, listing) = verified.into_parts();
        let kind = KeyKind::of(&secret);
        let messages_destination = messages_destination(provider, base)?;
        let listing = provider
            .supported_listing(&listing)
            .map_err(|error| error.to_string())?;
        let model = provider
            .default_model(&listing)
            .map_err(|error| error.to_string())?;
        let ids =
            grapt_store::OsRandomIds::seed().map_err(|_| "connection identity is unavailable")?;
        let (credential_file, discovery_file) = next_key_files(
            &connection,
            records
                .connections
                .iter()
                .find(|record| record.id == connection),
            ids.mint().as_str(),
        )
        .map_err(|error| error.to_string())?;
        let proposed = Connection {
            id: connection.clone(),
            catalog_provider: ProviderId::new(provider.id()).ok_or("invalid provider identity")?,
            family: provider.family(),
            method: environment
                .as_ref()
                .map_or(kind.method(), |name| AuthMethod::Env { name: name.clone() }),
            label,
            endpoint: Some(
                messages_destination
                    .as_ref()
                    .map_or(base, |destination| destination.as_str())
                    .into(),
            ),
            watsonx_project,
            account: AccountId::new(kind.account()).ok_or("invalid key account")?,
            route: ModelRouteId::new(provider.route()).ok_or("invalid key route")?,
            credential_version: CredentialVersion::new(format!("key-{}", ids.mint().as_str()))
                .ok_or("invalid credential version")?,
            policy_version: PolicyVersion::new("connection-setup-v1")
                .ok_or("invalid connection policy")?,
            credential_file,
            discovery_file,
            oauth_file: None,
            credential_format: kind.format(
                &binding,
                environment.is_some(),
                cloudflare,
                messages_destination,
            ),
        };
        replace_or_add(&mut records, proposed);
        self.select_default_model(&mut records, &connection, provider, &listing, model)?;
        let approval = grapt_platform::profile_configuration::ConnectionChange::prepare(
            &self.root,
            current.as_ref(),
            &records,
        )
        .map_err(|error| error.to_string())?;
        let (prepared, commit) = if environment.is_some() {
            drop(secret);
            store.install_environment_with(&records, &connection, &listing, &binding, || {
                self.prepare_generation(&records)
            })
        } else {
            store.install_key_with(
                &records,
                &connection,
                secret,
                &binding,
                &listing,
                grapt_store::SystemClock.now(),
                || self.prepare_generation(&records),
            )
        }
        .map_err(|error| error.to_string())?;
        self.publish_generation(prepared, approval, commit)
            .map_err(InstallRefusal::from)
    }

    pub(super) fn prepare_generation(&self, records: &Connections) -> std::io::Result<Prepared> {
        if !self.activate {
            grapt_platform::PublishedConfig::validate_pending_connections(&self.root, records)
                .map_err(std::io::Error::other)?;
            return Ok(Prepared::Pending);
        }
        let application = self.application();
        if records.connections.is_empty() {
            let application = application
                .ok_or_else(|| std::io::Error::other("no execution application is connected"))?;
            let generation = crate::providers::generation::Generation::disconnected(
                &application.catalog_snapshot(),
            );
            return Ok(Prepared::Update(application, generation));
        }
        let endpoint =
            crate::providers::endpoint::provider_endpoint().map_err(std::io::Error::other)?;
        if let Some(application) = application {
            let inputs = grapt_platform::PreparedProviderInputs::prepare_pending_connections(
                &self.root, records,
            )
            .map_err(std::io::Error::other)?;
            let generation = application
                .prepare_provider_generation(inputs, &endpoint, self.limits)
                .map_err(std::io::Error::other)?;
            Ok(Prepared::Update(application, generation))
        } else {
            let platform =
                grapt_platform::PlatformOwner::prepare_pending_connections(&self.root, records)
                    .map_err(std::io::Error::other)?;
            let mut parts = platform
                .into_provider_parts()
                .map_err(std::io::Error::other)?;
            let secondary = parts.take_secondary_credentials();
            let (mut event_store, targets, _build, credential, _first_contact) =
                parts.into_components();
            crate::commit_executor::install(&mut event_store);
            let (application, driver, _plugins) = crate::assembly::open_production_application(
                &self.root,
                event_store,
                crate::assembly::ProviderWiring {
                    targets,
                    credential,
                    secondary_credentials: secondary,
                    endpoint,
                    limits: self.limits,
                },
                Arc::clone(&self.hub),
                self.external_host,
            )
            .map_err(std::io::Error::other)?;
            Ok(Prepared::First(application, driver))
        }
    }

    pub(super) fn publish_generation(
        &self,
        prepared: Prepared,
        approval: grapt_platform::profile_configuration::ConnectionChange,
        commit: grapt_connections::store::InstallCommit,
    ) -> Result<(), PublishGenerationError> {
        if let Err(error) = approval.commit() {
            crate::diagnostics::report(format!(
                "connection metadata changed; profile approval update refused ({:?})",
                error.kind()
            ));
        }
        match prepared {
            Prepared::Pending => (),
            Prepared::Update(application, generation) => publish(&application, generation),
            Prepared::First(application, driver) => {
                self.ports
                    .install(application.clone(), application.clone())
                    .map_err(PublishGenerationError::SlotInstall)?;
                match self.application.lock() {
                    Ok(mut current) => *current = Some(Arc::clone(&application)),
                    Err(poisoned) => *poisoned.into_inner() = Some(Arc::clone(&application)),
                }
                let sender = match self.driver.lock() {
                    Ok(mut sender) => sender.take(),
                    Err(poisoned) => poisoned.into_inner().take(),
                }
                .ok_or(PublishGenerationError::ActivationOwnerUnavailable)?;
                sender
                    .send(driver)
                    .map_err(|_| PublishGenerationError::ServiceStopped)?;
                notify_providers_changed(&application);
            }
        }
        if let Some(reason) = commit.cleanup_error {
            crate::diagnostics::report(format!(
                "connection metadata changed; staging cleanup will retry on next change ({reason:?})"
            ));
        }
        if let Some(reason) = commit.durability_error {
            crate::diagnostics::report(format!(
                "connection metadata changed; metadata directory durability is uncertain ({reason:?})"
            ));
        }
        Ok(())
    }
}

/// Whether the listing row for `model`, with its catalog record, offers
/// `variant`, read as the model inventory reads it.
fn offers_variant(
    provider: KeyProvider,
    listing: &[u8],
    model: &str,
    variant: &grapt_types::ModelVariantId,
    catalog: Option<&serde_json::Value>,
) -> Result<bool, SelectionRefusal> {
    let parsed: serde_json::Value = serde_json::from_slice(listing)
        .map_err(|_| SelectionRefusal::Diagnostic("invalid verified model list"))?;
    let Some(row) = parsed["data"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"].as_str() == Some(model)))
    else {
        return Ok(false);
    };
    Ok(
        grapt_platform::offered_variants(provider.id(), model, row, catalog)
            .map_err(SelectionRefusal::Inventory)?
            .contains(variant),
    )
}

/// Publish `generation` and tell every connected client its models may have
/// changed, so an open picker re-reads them instead of keeping the old list.
pub(super) fn publish(
    application: &ServerApplication,
    generation: crate::providers::generation::Generation,
) {
    application.providers.publish(generation);
    notify_providers_changed(application);
}

fn notify_providers_changed(application: &ServerApplication) {
    use grapt_api::wire::{DogfoodEvent, FiniteF64, LiveEvent, ProvidersChangedData, WireId};
    use grapt_types::IdAuthority;
    let id =
        WireId::<grapt_types::EventId>::parse(format!("evt_{}", application.ids.mint().as_str()));
    let created = FiniteF64::try_new(application.clock.now().as_millis() as f64);
    let (Some(id), Ok(created)) = (id, created) else {
        crate::diagnostics::report(
            "provider refresh hint unavailable: invalid event identity".into(),
        );
        return;
    };
    let event =
        DogfoodEvent::ProvidersChanged(LiveEvent::new(id, created, ProvidersChangedData {}));
    if let Err(error) = application.hub.publish(&event) {
        crate::diagnostics::report(format!("provider refresh hint unavailable: {error}"));
    }
}

#[cfg(test)]
mod variant_tests {
    use super::*;

    #[test]
    fn a_variant_stays_only_while_the_live_row_offers_it() -> Result<(), String> {
        let provider = KeyProvider::from_id("custom")
            .map_err(|error| error.to_string())?
            .ok_or("custom provider")?;
        let listing = br#"{"data":[{"id":"local","max_model_len":65536,
            "supported_reasoning_levels":[{"effort":"low"}]}]}"#;
        let variant = |name: &str| grapt_types::ModelVariantId::new(name).ok_or("variant");
        assert!(
            offers_variant(provider, listing, "local", &variant("low")?, None)
                .map_err(|error| error.to_string())?
        );
        assert!(
            !offers_variant(provider, listing, "local", &variant("high")?, None)
                .map_err(|error| error.to_string())?
        );
        assert!(
            !offers_variant(provider, listing, "absent", &variant("low")?, None)
                .map_err(|error| error.to_string())?
        );
        Ok(())
    }
}
