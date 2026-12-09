use std::ffi::OsStr;

pub use grapt_types::service_tier::{InvalidServiceTier, ServiceTier};

use crate::{ConfigValue, Resolution};

pub const SERVICE_TIER_ENV: &str = "GRAPT_SERVICE_TIER";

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
