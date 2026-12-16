//! Secret-free IBM project and regional destination, selected in Connect.

use crate::catalog::{CatalogError, KeyProvider};

#[derive(Debug, thiserror::Error)]
pub enum WatsonxSetupError {
    #[error("enter an IBM watsonx region, such as us-south")]
    InvalidRegion,
    #[error("enter an IBM project identifier")]
    InvalidProject,
    #[error("{0}")]
    Listing(#[from] CatalogError),
}

#[derive(Debug)]
pub struct WatsonxSetupInput {
    pub region: String,
    pub project: String,
    pub model: String,
}

#[derive(Debug)]
pub struct Setup {
    pub(crate) base: String,
    pub(crate) project: grapt_types::WatsonxProjectId,
    pub(crate) model: String,
    pub(crate) listing: Vec<u8>,
}

impl Setup {
    pub fn new(
        provider: KeyProvider,
        request: WatsonxSetupInput,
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
        let project = grapt_types::WatsonxProjectId::new(request.project)
            .ok_or(WatsonxSetupError::InvalidProject)?;
        let model = request.model;
        let listing = provider.watsonx_listing(&model)?;
        Ok(Self {
            base: format!("https://{region}.ml.cloud.ibm.com"),
            project,
            model,
            listing,
        })
    }
}
