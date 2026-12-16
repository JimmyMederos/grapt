//! Secret-free Bedrock form validation; credentials stay in the shared key owner.

use crate::{
    catalog::{CatalogError, KeyProvider},
    store::Family,
};

#[derive(Debug, thiserror::Error)]
pub enum BedrockSetupError {
    #[error("Bedrock setup is only valid for Amazon Bedrock")]
    UnexpectedForProvider,
    #[error("Bedrock requires a region and model in the Connect form")]
    MissingConfiguration,
    #[error("invalid Bedrock region")]
    InvalidRegion,
    #[error("{0}")]
    AwsSelection(#[from] grapt_login::aws::AwsError),
    #[error("invalid Bedrock endpoint")]
    InvalidEndpoint,
    #[error("{0}")]
    Listing(#[from] CatalogError),
}

#[derive(Debug)]
pub enum BedrockAuthInput<'a> {
    Bearer,
    AwsChain { profile: Option<&'a str> },
}

#[derive(Debug)]
pub struct BedrockSetupInput<'a> {
    pub region: &'a str,
    pub model: &'a str,
    pub endpoint: Option<&'a str>,
    pub auth: Option<BedrockAuthInput<'a>>,
}

#[derive(Debug)]
pub struct Prepared {
    pub(crate) base: String,
    pub(crate) model: String,
    pub(crate) listing: Vec<u8>,
    pub(crate) aws: Option<grapt_login::aws::Selection>,
}

pub fn prepare(
    provider: KeyProvider,
    native: Option<BedrockSetupInput<'_>>,
) -> Result<Option<Prepared>, BedrockSetupError> {
    if provider.family() != Family::BedrockConverse {
        return if native.is_some() {
            Err(BedrockSetupError::UnexpectedForProvider)
        } else {
            Ok(None)
        };
    }
    let native = native.ok_or(BedrockSetupError::MissingConfiguration)?;
    let region = native.region;
    if region.is_empty()
        || region.len() > 64
        || region.starts_with('-')
        || region.ends_with('-')
        || region.contains("--")
        || !region
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(BedrockSetupError::InvalidRegion);
    }
    let aws = match native.auth {
        Some(BedrockAuthInput::AwsChain { profile }) => Some(grapt_login::aws::Selection::new(
            region.into(),
            profile.map(str::to_owned),
        )?),
        Some(BedrockAuthInput::Bearer) | None => None,
    };
    let base = native.endpoint.map(str::to_owned).unwrap_or_else(|| {
        let domain = if region.starts_with("cn-") {
            "amazonaws.com.cn"
        } else {
            "amazonaws.com"
        };
        format!("https://bedrock-runtime.{region}.{domain}")
    });
    grapt_login::vault::ApiDestination::parse(&base)
        .map_err(|_| BedrockSetupError::InvalidEndpoint)?;
    let model = native.model.to_owned();
    let listing = provider.bedrock_listing(&model)?;
    Ok(Some(Prepared {
        base,
        model,
        listing,
        aws,
    }))
}
