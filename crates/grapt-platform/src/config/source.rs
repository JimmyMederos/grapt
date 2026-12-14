//! Where the platform spec comes from: the service-owned connection
//! generation when one exists, else the legacy profile document; and the
//! model inventory that spec loads.
use super::connections;
use super::*;

pub(super) fn derive_spec(
    resolution: &Resolution<'_>,
    root: &Path,
) -> Result<PlatformSpec, ConfigPublicationError> {
    derive_spec_with_connections(resolution, root, None)
}

pub(super) fn derive_spec_with_connections(
    resolution: &Resolution<'_>,
    root: &Path,
    proposed: Option<grapt_connections::store::Connections>,
) -> Result<PlatformSpec, ConfigPublicationError> {
    let legacy_store_authority = legacy_store_authority(resolution)?;
    let build = required_string(resolution, &["product", "build"], "$.product.build")?;
    let catalog = match proposed {
        Some(connections) => connections::catalog(resolution, connections)?,
        None => match connections::read(root)? {
            Some(connections) => connections::catalog(resolution, connections)?,
            None => legacy_catalog(resolution)?,
        },
    };
    Ok(PlatformSpec {
        legacy_store_authority,
        build,
        catalog,
    })
}

pub(super) fn load_inventory(
    spec: &mut PlatformSpec,
    resolution: &Resolution<'_>,
    root: &Path,
) -> Result<(), ConfigPublicationError> {
    if spec.catalog.provider().as_str() == "deterministic" {
        return Err(ConfigPublicationError::LocalModeRemoved);
    }
    if connections::configuration_only(spec, resolution, root)? {
        return Ok(());
    }
    let source = if spec.catalog.managed_connections {
        // Each managed connection supplies its own listing. The provider-list
        // composer merges optional catalog metadata when it is present.
        None
    } else {
        optional_string(resolution, &["catalog", "source"], "$.catalog.source")?
    };
    let Some(source) = source else {
        if spec.catalog.managed_connections
            || matches!(
                spec.catalog.primary.protocol_family,
                ProtocolFamily::OpenAiCompatible
                    | ProtocolFamily::OpenAiResponses
                    | ProtocolFamily::CohereChat
            )
        {
            let accounts = inventory_accounts(&spec.catalog);
            spec.catalog.inventory = Some(Arc::new(
                crate::ModelInventory::load_provider_lists(
                    root,
                    &accounts,
                    &spec.catalog.model,
                    &spec.catalog.family,
                    context_window_override(&spec.catalog, resolution)?,
                )
                .map_err(|error| ConfigPublicationError::Load(Box::new(error)))?,
            ));
        }
        return Ok(());
    };
    let provider = spec.catalog.primary.catalog_provider.as_str();
    let family = family_spelling(spec.catalog.primary.protocol_family);
    COMPOSED_CATALOGS
        .iter()
        .find(|pair| pair.source == source && pair.provider == provider && pair.family == family)
        .ok_or_else(|| ConfigPublicationError::CatalogComposition {
            catalog_source: source.to_owned(),
            provider_id: provider.to_owned(),
            protocol_family: family.to_owned(),
        })?;
    let accounts = inventory_accounts(&spec.catalog);
    let window = context_window_override(&spec.catalog, resolution)?;
    spec.catalog.inventory = Some(Arc::new(
        crate::ModelInventory::load(root, &accounts, window)
            .map_err(|error| ConfigPublicationError::Load(Box::new(error)))?,
    ));
    Ok(())
}

fn inventory_accounts(catalog: &CatalogSpec) -> Vec<crate::model_inventory::InventoryAccount> {
    use crate::model_inventory::{DiscoveryShape, InventoryAccount, Metadata};
    catalog
        .accounts()
        .enumerate()
        .map(|(index, account)| InventoryAccount {
            provider: account.provider.clone(),
            catalog_provider: account.catalog_provider.clone(),
            label: account.label.clone(),
            discovery: account.discovery.clone(),
            metadata: if account.protocol_family == ProtocolFamily::ChatGptCodex {
                Metadata::CatalogOrListing
            } else {
                Metadata::Catalog
            },
            shape: match account.protocol_family {
                ProtocolFamily::ChatGptCodex => DiscoveryShape::Codex,
                _ if catalog.managed_connections || index > 0 => {
                    DiscoveryShape::ProviderListOrLegacyCodex
                }
                _ => DiscoveryShape::ProviderList,
            },
        })
        .collect()
}
