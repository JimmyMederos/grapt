//! Secret-free Azure form validation before credential work.
use grapt_api::wire::AzureProviderRequestDto;
use grapt_connections::catalog::{CatalogError, KeyProvider};

#[derive(Debug, thiserror::Error)]
pub(super) enum AzureSetupError {
    #[error("Azure setup is only valid for Azure connections")]
    UnexpectedForProvider,
    #[error("Azure requires an endpoint, deployment and catalog model")]
    MissingConfiguration,
    #[error("use an HTTPS Azure resource endpoint or its /openai/v1 API base")]
    InvalidEndpoint,
    #[error("{0}")]
    CliEndpoint(#[from] grapt_login::azure::AzureError),
    #[error("{0}")]
    Listing(#[from] CatalogError),
}

pub(super) struct Prepared {
    pub(super) base: String,
    pub(super) deployment: String,
    pub(super) listing: Vec<u8>,
    pub(super) cli: bool,
}

pub(super) fn prepare(
    provider: KeyProvider,
    native: Option<&AzureProviderRequestDto>,
) -> Result<Option<Prepared>, AzureSetupError> {
    if !provider.is_azure() {
        return if native.is_some() {
            Err(AzureSetupError::UnexpectedForProvider)
        } else {
            Ok(None)
        };
    }
    let native = native.ok_or(AzureSetupError::MissingConfiguration)?;
    let base = grapt_login::key::azure::api_base(native.endpoint.as_str())
        .map_err(|_| AzureSetupError::InvalidEndpoint)?;
    let cli = matches!(
        native.auth.as_present(),
        Some(grapt_api::wire::AzureAuthRequestDto::AzureCli)
    );
    if cli {
        grapt_login::azure::validate_endpoint(&base)?;
    }
    let deployment = native.deployment.as_str().to_owned();
    let listing = provider.azure_listing(&deployment, native.model.as_str())?;
    Ok(Some(Prepared {
        base,
        deployment,
        listing,
        cli,
    }))
}
