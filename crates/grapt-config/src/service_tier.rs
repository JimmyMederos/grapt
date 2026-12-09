use std::ffi::OsStr;

pub use grapt_types::service_tier::{InvalidServiceTier, ServiceTier, SERVICE_TIER_ENV};

use crate::{ConfigValue, Resolution};

/// Resolve the tier from an already approved profile and a caller-owned
/// environment value. Validate the profile even when the environment wins.
pub fn resolve_service_tier(
    profile: &Resolution<'_>,
    environment: Option<&OsStr>,
) -> Result<Option<ServiceTier>, InvalidServiceTier> {
    let configured = profile
        .contributions_at(&["service_tier"])
        .last()
        .map(|contribution| parse(contribution.value()))
        .transpose()?;
    environment
        .map(|value| value.to_str().ok_or(InvalidServiceTier)?.parse())
        .transpose()
        .map(|override_tier| override_tier.or(configured))
}

fn parse(value: &ConfigValue) -> Result<ServiceTier, InvalidServiceTier> {
    value.as_str().ok_or(InvalidServiceTier)?.parse()
}
