use std::str::FromStr;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("service tier must be auto, default, flex, or priority")]
pub struct InvalidServiceTier;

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
