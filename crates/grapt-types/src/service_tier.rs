use std::str::FromStr;

pub const SERVICE_TIER_ENV: &str = "GRAPT_SERVICE_TIER";

/// The request's OpenAI processing tier. An absent option leaves the tier
/// to the provider's defaults, independently of the explicit `auto` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceTier {
    Auto,
    Default,
    Flex,
    Priority,
}

impl ServiceTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Default => "default",
            Self::Flex => "flex",
            Self::Priority => "priority",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidServiceTier;

impl std::fmt::Display for InvalidServiceTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("service tier must be auto, default, flex, or priority")
    }
}

impl std::error::Error for InvalidServiceTier {}

impl FromStr for ServiceTier {
    type Err = InvalidServiceTier;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "auto" => Ok(Self::Auto),
            "default" => Ok(Self::Default),
            "flex" => Ok(Self::Flex),
            "priority" => Ok(Self::Priority),
            _ => Err(InvalidServiceTier),
        }
    }
}
