//! Synchronous install and generation publication, after network validation.
use super::*;
use grapt_connections::setup::install::{
    prepare_key_connection, KeyConnectionInput, KeyRecordError, PreparedKeyInstall,
};
use grapt_connections::setup::{connection_id, replace_or_add, ConnectionIdError};
use grapt_connections::store::DefaultModel;
use grapt_types::{ModelId, ProviderId};

pub(super) use grapt_connections::setup::install::KeySource;

#[derive(Debug, thiserror::Error)]
pub(super) enum PublishGenerationError {
    #[error("{0}")]
    SlotInstall(&'static str),
    #[error("provider activation owner is unavailable")]
    ActivationOwnerUnavailable,
    #[error("service stopped during provider activation")]
    ServiceStopped,
}

pub(super) struct KeyInstallRequest<'a> {
    pub(super) provider: KeyProvider,
    pub(super) base: &'a str,
    pub(super) label: String,
    pub(super) before: Option<Connections>,
    pub(super) source: KeySource,
    pub(super) connection: ProviderId,
}

pub(super) enum Prepared {
    Pending,
    First(Arc<ServerApplication>, crate::prompt_driver::PromptDriver),
    Update(
        Arc<ServerApplication>,
        crate::providers::generation::Generation,
    ),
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
    #[error("{0}")]
    KeyRecord(#[from] KeyRecordError),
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
        let ids =
            grapt_store::OsRandomIds::seed().map_err(|_| "connection identity is unavailable")?;
        let PreparedKeyInstall {
            proposed,
            secret,
            binding,
            listing,
            model,
            environment,
        } = prepare_key_connection(
            &records,
            KeyConnectionInput {
                connection: &connection,
                provider,
                base,
                label,
                source,
            },
            &ids,
        )?;
        replace_or_add(&mut records, proposed);
        self.select_default_model(&mut records, &connection, provider, &listing, model)?;
        let approval = grapt_platform::profile_configuration::ConnectionChange::prepare(
            &self.root,
            current.as_ref(),
            &records,
        )
        .map_err(|error| error.to_string())?;
        let (prepared, commit) = if environment {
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
                    histories: Default::default(),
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
