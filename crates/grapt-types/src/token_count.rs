//! Exact token counts shared by observations and compatibility projections.

use std::fmt;

/// This lane's contiguous exact-integer ceiling: the largest `N` for which
/// every integer in `[0, N]` is exactly representable as an IEEE-754 binary64.
///
/// This is `2^53 = 9,007,199,254,740,992`, not JavaScript's
/// `Number.MAX_SAFE_INTEGER` (`2^53 - 1`). Some larger isolated integers are
/// representable, but this compatibility vocabulary deliberately refuses the
/// sparse region so every admitted count remains in one contiguous domain.
pub const MAX_EXACT_TOKEN_COUNT: u64 = 1u64 << 53;

/// Why a token count was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenCountError {
    /// A contract number that is NaN or infinite.
    NotFinite(crate::money::NonFinite),
    /// A count below zero. See the module note: a deliberate, disclosed
    /// narrowing of the contract's `Schema.Finite` leaf.
    Negative,
    /// A contract number with a fractional part. A token count is a count.
    NotIntegral,
    /// A count above [`MAX_EXACT_TOKEN_COUNT`], which the compatibility DTO's
    /// lane-owned contiguous count domain refuses.
    AboveExactBound { value: u64 },
    /// A finite contract number above the lane bound, refused before the cast.
    /// `value_bits` is the exact IEEE-754 representation supplied at the public
    /// edge; it replaces the held tip's fabricated `2^53 + 1` sentinel.
    ContractNumberAboveExactBound { value_bits: u64 },
    /// A sum that left this lane's contiguous count domain. Refused, never
    /// saturated or admitted merely because one sparse binary64 value exists.
    SumAboveExactBound,
}

impl fmt::Display for TokenCountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenCountError::NotFinite(kind) => write!(
                f,
                "a TokenUsage.Info leaf is Schema.Finite and refuses {}",
                kind.label()
            ),
            TokenCountError::Negative => f.write_str("a token count is unsigned; negative refused"),
            TokenCountError::NotIntegral => {
                f.write_str("a token count is a count; a fractional value is refused")
            }
            TokenCountError::AboveExactBound { value } => write!(
                f,
                "token count {value} exceeds {MAX_EXACT_TOKEN_COUNT}, this lane's \
                 contiguous exact-integer ceiling"
            ),
            TokenCountError::ContractNumberAboveExactBound { value_bits } => write!(
                f,
                "contract number {} (binary64 bits 0x{value_bits:016x}) exceeds \
                 {MAX_EXACT_TOKEN_COUNT}, this lane's contiguous exact-integer ceiling",
                f64::from_bits(*value_bits)
            ),
            TokenCountError::SumAboveExactBound => write!(
                f,
                "a sum of token counts exceeded {MAX_EXACT_TOKEN_COUNT}; refused \
                 rather than saturated or wrapped"
            ),
        }
    }
}

impl std::error::Error for TokenCountError {}

/// One `TokenUsage.Info` leaf: a non-negative count that the compatibility
/// DTO can carry exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TokenCount(u64);

impl TokenCount {
    /// A count of zero. This is an OBSERVED zero — it is never what an absent
    /// measurement becomes. See [`crate::TokenUsageInfo::from_observed`].
    pub const ZERO: TokenCount = TokenCount(0);

    /// Construct from an internal unsigned count, enforcing this lane's
    /// contiguous exact-integer ceiling.
    pub fn new(value: u64) -> Result<Self, TokenCountError> {
        if value > MAX_EXACT_TOKEN_COUNT {
            return Err(TokenCountError::AboveExactBound { value });
        }
        Ok(TokenCount(value))
    }

    /// Construct from a legacy `tokens_* INTEGER` column, which is signed at
    /// the storage layer even though the value is a counter.
    pub fn from_legacy_column(value: i64) -> Result<Self, TokenCountError> {
        if value < 0 {
            return Err(TokenCountError::Negative);
        }
        // Non-negative i64 always fits u64; the contract bound is checked next.
        Self::new(value.unsigned_abs())
    }

    /// Construct from a contract number, applying every rule the DTO implies.
    pub fn from_contract_number(value: f64) -> Result<Self, TokenCountError> {
        if let Some(kind) = crate::money::NonFinite::classify(value) {
            return Err(TokenCountError::NotFinite(kind));
        }
        if value < 0.0 {
            return Err(TokenCountError::Negative);
        }
        if value.fract() != 0.0 {
            return Err(TokenCountError::NotIntegral);
        }
        // Checked before the cast so this public edge returns a distinct,
        // exact refusal containing the supplied binary64 bits. Removing this
        // guard still refuses later through `new`, but loses which f64 crossed
        // the edge; the dedicated UT mutant proves that distinction.
        if value > MAX_EXACT_TOKEN_COUNT as f64 {
            return Err(TokenCountError::ContractNumberAboveExactBound {
                value_bits: value.to_bits(),
            });
        }
        Self::new(value as u64)
    }

    /// The count as an internal unsigned value.
    pub fn value(self) -> u64 {
        self.0
    }

    /// The count as the contract number. Total and lossless inside the lane's
    /// contiguous exact-integer domain.
    pub fn as_contract_number(self) -> f64 {
        self.0 as f64
    }

    /// Add two counts, refusing a total outside this lane's contiguous count
    /// domain. Note this re-checks the LANE bound, not merely `u64` overflow:
    /// sparse larger values may be binary64-representable but are deliberately
    /// outside the admitted domain.
    pub fn checked_add(self, other: TokenCount) -> Result<Self, TokenCountError> {
        let sum = self
            .0
            .checked_add(other.0)
            .ok_or(TokenCountError::SumAboveExactBound)?;
        if sum > MAX_EXACT_TOKEN_COUNT {
            return Err(TokenCountError::SumAboveExactBound);
        }
        Ok(TokenCount(sum))
    }
}
