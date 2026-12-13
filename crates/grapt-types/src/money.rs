//! Monetary compatibility vocabulary.
//!
//! This module owns ONE value: the Rust counterpart of the frozen engine's
//! `Money.USD`. It is a **compatibility** type — its job is to be
//! interchangeable with a value the frozen oracle engine emits, not to be
//! the reconstruction's internal accounting model. Internal per-attempt spend
//! is [`crate::AttemptSpend`] and internal per-field usage is
//! [`crate::usage`]; neither is replaced or weakened here.
//!
//! # What the frozen contract actually says
//!
//! Oracle `430859db`, `packages/schema/src/money.ts`:
//!
//! ```text
//! export const USD = Schema.Finite.pipe(
//!   Schema.brand("Money.USD"),
//!   statics((schema) => ({ zero: schema.make(0) })),
//! )
//! ```
//!
//! and the generated compatibility artifacts agree: `MoneyUSD = number` in
//! `compat/generated-client/promise/generated/types.ts`, `{"type":"number"}`
//! in `compat/openapi/openapi.json`.
//!
//! Three consequences are read directly off that, and none of them is a choice
//! this lane made:
//!
//! 1. **`Schema.Finite` refuses NaN and both infinities.** So does
//!    [`MoneyUsd::new`]. This is the whole of the contract's validation.
//! 2. **The brand carries no sign constraint.** `Schema.Finite` is not
//!    `Schema.NonNegative`, so a negative amount is a value the oracle
//!    accepts. This type accepts it too — see the sign note below.
//! 3. **The representation is a JS `number`, i.e. an IEEE-754 double.** A
//!    decimal type would be better product engineering and would NOT
//!    round-trip what the oracle emits; the legacy column is `cost REAL`.
//!    Faithfulness wins for a compatibility DTO.
//!
//! # The sign decision, and why it differs from the token counters
//!
//! [`MoneyUsd`] accepts a negative amount; [`crate::TokenCount`] refuses one.
//! That asymmetry is derived, not arbitrary:
//!
//! * Nothing in the campaign's law types money as non-negative, and a credit,
//!   refund or correcting adjustment is representable in the frozen contract.
//!   Narrowing here would invent a value the oracle accepts and we refuse.
//! * A token counter, by contrast, has a ratified non-negative owner already
//!   in this crate — `UsageField(Option<u64>)` and `AttemptSpend(u64)` — and
//!   sits beside `EventSeq` ("non-negative sequence") and `ContentOrdinal`
//!   ("non-negative ordinal"). A negative count has no admitted producer.
//!
//! # Negative zero
//!
//! `-0.0` is normalised to `0.0` at construction. In the oracle `-0 === 0` and
//! `JSON.stringify(-0)` is `"0"`, so an un-normalised `-0.0` would be a Rust
//! value that compares and serialises differently from the JavaScript one it
//! claims to be compatible with, while `PartialEq` still called them equal.

use std::fmt;

/// Which non-finite value was refused. Kept distinct rather than collapsed to
/// one "not finite" case: a NaN cost and an infinite cost come from different
/// upstream defects, and a receipt that cannot tell them apart cannot say
/// which one it saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NonFinite {
    /// The value was NaN.
    Nan,
    /// The value was `+∞`.
    PositiveInfinity,
    /// The value was `-∞`.
    NegativeInfinity,
}

impl NonFinite {
    /// Classify a value the contract refuses, or `None` when it is finite.
    /// Shared with [`crate::usage_compat`] so both halves of the
    /// compatibility vocabulary apply ONE reading of `Schema.Finite`.
    pub(crate) fn classify(value: f64) -> Option<Self> {
        if value.is_nan() {
            Some(NonFinite::Nan)
        } else if value == f64::INFINITY {
            Some(NonFinite::PositiveInfinity)
        } else if value == f64::NEG_INFINITY {
            Some(NonFinite::NegativeInfinity)
        } else {
            None
        }
    }

    /// The label used in refusal messages and in the acceptance corpus, so the
    /// corpus and the code cannot drift into two vocabularies.
    pub fn label(self) -> &'static str {
        match self {
            NonFinite::Nan => "nan",
            NonFinite::PositiveInfinity => "positive-infinity",
            NonFinite::NegativeInfinity => "negative-infinity",
        }
    }
}

/// Why a monetary amount was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MoneyError {
    /// The frozen contract is `Schema.Finite`; this value is not finite.
    NotFinite(NonFinite),
    /// A sum of two finite amounts left the finite range. Refused rather than
    /// saturated: a silently clamped total is a wrong number that looks right.
    SumNotFinite(NonFinite),
}

impl fmt::Display for MoneyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MoneyError::NotFinite(kind) => {
                write!(f, "Money.USD is Schema.Finite and refuses {}", kind.label())
            }
            MoneyError::SumNotFinite(kind) => write!(
                f,
                "sum of two finite Money.USD amounts reached {}; refused rather than saturated",
                kind.label()
            ),
        }
    }
}

impl std::error::Error for MoneyError {}

/// A `Money.USD`-compatible amount: a finite IEEE-754 double, exactly what the
/// frozen brand admits.
///
/// `Eq`/`Hash` are deliberately NOT implemented. The inner value is a float
/// and the contract's own type is a float; pretending to a total equality this
/// representation does not have would be a lie in the type system.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct MoneyUsd(f64);

impl MoneyUsd {
    /// The frozen `Money.USD.zero` static.
    pub const ZERO: MoneyUsd = MoneyUsd(0.0);

    /// Construct from a contract number, refusing exactly what
    /// `Schema.Finite` refuses. `-0.0` normalises to `0.0`.
    pub fn new(amount: f64) -> Result<Self, MoneyError> {
        match NonFinite::classify(amount) {
            Some(kind) => Err(MoneyError::NotFinite(kind)),
            // `-0.0 == 0.0` is true, so this arm also catches negative zero.
            None if amount == 0.0 => Ok(MoneyUsd(0.0)),
            None => Ok(MoneyUsd(amount)),
        }
    }

    /// Construct from the legacy `session.cost REAL` column. Separate from
    /// [`MoneyUsd::new`] so a receipt can say which source a value came in
    /// through, and so the legacy edge has one named entry point rather than
    /// being spelled out at each call site. Keep the call here direct: the
    /// legacy edge has its own sign and finite witnesses, and its resurrection
    /// mutants replace this exact call rather than relying on witnesses for a
    /// different constructor.
    pub fn from_legacy_column(amount: f64) -> Result<Self, MoneyError> {
        Self::new(amount)
    }

    /// The amount as the contract number. Total: every constructed value is
    /// finite, so this cannot produce something the contract refuses.
    pub fn amount(self) -> f64 {
        self.0
    }

    /// Add two amounts, refusing a sum that leaves the finite range.
    ///
    /// There is deliberately no `impl Add`: `+` would have to either panic or
    /// return a non-finite value, and both are worse than making the caller
    /// see the refusal.
    pub fn checked_add(self, other: MoneyUsd) -> Result<Self, MoneyError> {
        let sum = self.0 + other.0;
        match NonFinite::classify(sum) {
            Some(kind) => Err(MoneyError::SumNotFinite(kind)),
            None => Self::new(sum),
        }
    }
}

/// Public execution failure names carried by budgeted runs.
pub const USD_BUDGET_EXCEEDED: &str = "UsdBudgetExceeded";
pub const USD_BUDGET_UNVERIFIABLE: &str = "UsdBudgetUnverifiable";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsdBudgetFailureKind {
    Exceeded,
    Unverifiable,
}

impl UsdBudgetFailureKind {
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::Exceeded => "budget_exceeded",
            Self::Unverifiable => "budget_unverifiable",
        }
    }

    pub fn from_wire_name(name: &str) -> Option<Self> {
        [Self::Exceeded, Self::Unverifiable]
            .into_iter()
            .find(|kind| kind.wire_name() == name)
    }

    pub fn from_failure_name(name: &str) -> Option<Self> {
        match name {
            USD_BUDGET_EXCEEDED => Some(Self::Exceeded),
            USD_BUDGET_UNVERIFIABLE => Some(Self::Unverifiable),
            _ => None,
        }
    }
}

/// A finite, strictly positive USD limit explicitly chosen for one run.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct UsdLimit(MoneyUsd);

impl Eq for UsdLimit {}

impl UsdLimit {
    pub fn new(value: f64) -> Option<Self> {
        MoneyUsd::new(value)
            .ok()
            .filter(|amount| *amount > MoneyUsd::ZERO)
            .map(Self)
    }

    pub fn amount(self) -> MoneyUsd {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::MoneyUsd;

    // The usage-compat acceptance corpus executes every Money.USD refusal,
    // sign, sum and legacy-edge case; no row observes the static itself.
    #[test]
    fn the_zero_static_matches_the_frozen_zero() {
        assert_eq!(MoneyUsd::ZERO.amount().to_bits(), 0.0f64.to_bits());
        assert_eq!(MoneyUsd::new(0.0), Ok(MoneyUsd::ZERO));
    }
}
