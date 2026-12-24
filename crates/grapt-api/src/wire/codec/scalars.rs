//! Validated numeric and boolean wire scalar primitives.

use std::fmt;

use serde::de::{Error as DeError, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(transparent)]
pub struct FiniteF64(pub(super) f64);

/// A token count that every JavaScript consumer can carry without rounding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct SafeTokenCount(u64);

impl SafeTokenCount {
    pub const MAX: u64 = 9_007_199_254_740_991;

    pub fn try_new(value: u64) -> Result<Self, &'static str> {
        if value > Self::MAX {
            return Err("token count exceeds JavaScript safe integer range");
        }
        Ok(Self(value))
    }
}

impl<'de> Deserialize<'de> for SafeTokenCount {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = f64::deserialize(deserializer)?;
        if !value.is_finite() || value < 0.0 || value.fract() != 0.0 || value > Self::MAX as f64 {
            return Err(D::Error::custom(
                "token count must be a nonnegative safe integer",
            ));
        }
        Self::try_new(value as u64).map_err(D::Error::custom)
    }
}

impl FiniteF64 {
    pub fn try_new(value: f64) -> Result<Self, &'static str> {
        if !value.is_finite() {
            return Err("number must be finite");
        }
        Ok(Self(value))
    }

    pub fn as_f64(self) -> f64 {
        self.0
    }
}

impl<'de> Deserialize<'de> for FiniteF64 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = f64::deserialize(deserializer)?;
        Self::try_new(value).map_err(D::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FiniteOrSentinelF64 {
    Finite(FiniteF64),
    NaN,
    Infinity,
    NegativeInfinity,
}

impl Serialize for FiniteOrSentinelF64 {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Finite(value) => value.serialize(serializer),
            Self::NaN => serializer.serialize_str("NaN"),
            Self::Infinity => serializer.serialize_str("Infinity"),
            Self::NegativeInfinity => serializer.serialize_str("-Infinity"),
        }
    }
}

impl<'de> Deserialize<'de> for FiniteOrSentinelF64 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct NumberOrSentinelVisitor;
        impl Visitor<'_> for NumberOrSentinelVisitor {
            type Value = FiniteOrSentinelF64;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a finite number or exact NaN/Infinity/-Infinity sentinel")
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(FiniteOrSentinelF64::Finite(FiniteF64(value as f64)))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(FiniteOrSentinelF64::Finite(FiniteF64(value as f64)))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
            where
                E: DeError,
            {
                FiniteF64::try_new(value)
                    .map(FiniteOrSentinelF64::Finite)
                    .map_err(E::custom)
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: DeError,
            {
                match value {
                    "NaN" => Ok(FiniteOrSentinelF64::NaN),
                    "Infinity" => Ok(FiniteOrSentinelF64::Infinity),
                    "-Infinity" => Ok(FiniteOrSentinelF64::NegativeInfinity),
                    _ => Err(E::unknown_variant(value, &["NaN", "Infinity", "-Infinity"])),
                }
            }
        }
        deserializer.deserialize_any(NumberOrSentinelVisitor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WireI64(i64);

impl From<i64> for WireI64 {
    fn from(value: i64) -> Self {
        Self(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NonNegativeU64(u64);

impl From<u64> for NonNegativeU64 {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

macro_rules! validated_wire_scalar {
    ($name:ident, $ty:ty, $serialize:ident, $valid:expr, $message:literal) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name($ty);

        impl $name {
            pub fn try_new(value: $ty) -> Result<Self, &'static str> {
                if !($valid)(value) {
                    return Err($message);
                }
                Ok(Self(value))
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.$serialize(self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let value = <$ty>::deserialize(deserializer)?;
                Self::try_new(value).map_err(D::Error::custom)
            }
        }
    };
}

validated_wire_scalar!(
    PositiveU64,
    u64,
    serialize_u64,
    |value| value > 0,
    "integer must be positive"
);
validated_wire_scalar!(
    TrueValue,
    bool,
    serialize_bool,
    |value| value,
    "boolean must be true"
);
