//! Secret-free IBM project and regional destination, selected in Connect.
use super::*;
use grapt_connections::catalog::CatalogError;

#[derive(Debug, thiserror::Error)]
pub(super) enum WatsonxSetupError {
    #[error("enter an IBM watsonx region, such as us-south")]
    InvalidRegion,
    #[error("enter an IBM project identifier")]
    InvalidProject,
    #[error("{0}")]
    Listing(#[from] CatalogError),
}

pub(super) struct Setup {
    pub base: String,
    pub project: grapt_types::WatsonxProjectId,
    pub model: String,
    pub listing: Vec<u8>,
}
impl Setup {
    pub fn new(
        provider: KeyProvider,
        request: WatsonxProviderRequestDto,
    ) -> Result<Self, WatsonxSetupError> {
        let region = request.region.as_str();
        if region.is_empty()
            || region.len() > 63
            || region.starts_with('-')
            || region.ends_with('-')
            || !region
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(WatsonxSetupError::InvalidRegion);
        }
        let project = grapt_types::WatsonxProjectId::new(request.project.into_string())
            .ok_or(WatsonxSetupError::InvalidProject)?;
        let model = request.model.into_string();
        let listing = provider.watsonx_listing(&model)?;
        Ok(Self {
            base: format!("https://{region}.ml.cloud.ibm.com"),
            project,
            model,
            listing,
        })
    }
}
