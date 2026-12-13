//! One run's USD limit, shared by coding attempts and compaction calls.
use grapt_connections::catalog::pricing::{CatalogPrice, PriceUsage};
use grapt_provider::{ProtocolFamily, TokenUsage};
use grapt_types::{MoneyUsd, ResolvedModelTarget, UsdLimit};
use tokio::sync::watch;

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq)]
pub enum UsdBudgetError {
    #[error("USD budget reached: estimated spend ${spent} reached the ${limit} limit",
        spent = .spent.amount(), limit = .limit.amount().amount())]
    Exceeded { limit: UsdLimit, spent: MoneyUsd },
    #[error("The selected model has no bundled USD price. Choose an API model with catalog rates to enforce a budget.")]
    PricingUnavailable,
    #[error("The provider did not report enough token usage to enforce the USD budget. Choose a model with complete usage reporting.")]
    UsageUnavailable,
    #[error("USD budget could not be enforced because the cumulative estimate exceeded its numeric bound")]
    Arithmetic,
}

// Monetary amounts admit only finite values and normalize signed zero.
impl Eq for UsdBudgetError {}

/// A shared allowance carried by an owned child execution.
#[derive(Debug, Clone)]
pub struct SpendBudget(watch::Sender<BudgetState>);

/// One execution's inherited allowance and the allowance its current chain
/// publishes to children. The owner drops the scope with its prompt custody.
#[derive(Debug, Clone)]
pub struct SpendBudgetScope {
    inherited: Option<SpendBudget>,
    active: watch::Sender<Option<SpendBudget>>,
}

impl SpendBudgetScope {
    pub fn new(inherited: Option<SpendBudget>) -> Self {
        Self {
            inherited,
            active: watch::Sender::new(None),
        }
    }

    pub fn active(&self) -> Option<SpendBudget> {
        self.active.borrow().clone()
    }

    pub(crate) fn inherited(&self) -> Option<SpendBudget> {
        self.inherited.clone()
    }

    pub(crate) fn publish(&self, budget: Option<SpendBudget>) {
        self.active.send_replace(budget);
    }
}

impl PartialEq for SpendBudget {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

impl Eq for SpendBudget {}

#[derive(Debug, Clone, Copy)]
enum BudgetState {
    Open { limit: UsdLimit, spent: MoneyUsd },
    Stopped(UsdBudgetError),
}

impl SpendBudget {
    pub(crate) fn new(limit: UsdLimit) -> Self {
        Self(watch::Sender::new(BudgetState::Open {
            limit,
            spent: MoneyUsd::ZERO,
        }))
    }

    pub(crate) fn apply_limit(budget: &mut Option<Self>, limit: Option<UsdLimit>) {
        if let Some(limit) = limit {
            match budget {
                Some(budget) => budget.constrain(limit),
                None => *budget = Some(Self::new(limit)),
            }
        }
    }

    fn constrain(&self, maximum: UsdLimit) {
        self.0.send_modify(|state| {
            if let BudgetState::Open { limit, spent } = *state {
                *state = BudgetState::update(if maximum < limit { maximum } else { limit }, spent);
            }
        });
    }

    pub(crate) fn check(&self) -> Result<(), UsdBudgetError> {
        match *self.0.borrow() {
            BudgetState::Open { .. } => Ok(()),
            BudgetState::Stopped(error) => Err(error),
        }
    }

    /// Price one call of `target` at the service tier `opener` sends.
    pub(crate) fn attempt(
        &self,
        target: &ResolvedModelTarget,
        family: ProtocolFamily,
        opener: &grapt_provider::AttemptOpener,
    ) -> Result<ProviderCallSpend, UsdBudgetError> {
        self.check()?;
        let service_tier = opener.service_tier();
        let price = match family {
            ProtocolFamily::ChatGptCodex => Err(UsdBudgetError::PricingUnavailable),
            ProtocolFamily::GoogleGemini
            | ProtocolFamily::CohereChat
            | ProtocolFamily::VertexGemini
            | ProtocolFamily::OpenAiResponses
            | ProtocolFamily::AnthropicMessages
            | ProtocolFamily::VertexAnthropic
            | ProtocolFamily::OpenAiCompatible
            | ProtocolFamily::BedrockConverse
            | ProtocolFamily::WatsonxChat => CatalogPrice::bundled(
                target.provider().as_str(),
                target.model().as_str(),
                service_tier.map(grapt_provider::ServiceTier::as_str),
            )
            .map_err(|_| UsdBudgetError::PricingUnavailable),
        };
        let price = price.inspect_err(|error| self.charge(Err(*error)))?;
        Ok(ProviderCallSpend {
            budget: self.clone(),
            price,
            started: false,
        })
    }

    fn charge(&self, estimate: Result<MoneyUsd, UsdBudgetError>) {
        self.0.send_modify(|state| {
            if let BudgetState::Open { limit, spent } = *state {
                *state = match estimate.and_then(|cost| {
                    spent
                        .checked_add(cost)
                        .map_err(|_| UsdBudgetError::Arithmetic)
                }) {
                    Ok(spent) => BudgetState::update(limit, spent),
                    Err(error) => BudgetState::Stopped(error),
                };
            }
        });
    }
}

/// Admit one call against `budget`, if the Step has one; a refusal names why.
pub(crate) fn admit(
    budget: Option<&SpendBudget>,
    target: &ResolvedModelTarget,
    family: ProtocolFamily,
    opener: &grapt_provider::AttemptOpener,
) -> Result<Option<ProviderCallSpend>, crate::attempt_admission::AttemptAdmissionRefusal> {
    budget
        .map(|budget| budget.attempt(target, family, opener))
        .transpose()
        .map_err(
            |error| crate::attempt_admission::AttemptAdmissionRefusal::PlanRefused {
                detail: error.to_string(),
            },
        )
}

impl BudgetState {
    fn update(limit: UsdLimit, spent: MoneyUsd) -> Self {
        if spent >= limit.amount() {
            Self::Stopped(UsdBudgetError::Exceeded { limit, spent })
        } else {
            Self::Open { limit, spent }
        }
    }
}

/// A reader owns one charge. Once polled, dropping it without terminal usage
/// cannot authorize a retry whose spend would be unknown.
#[derive(Debug)]
pub(crate) struct ProviderCallSpend {
    budget: SpendBudget,
    price: CatalogPrice,
    started: bool,
}

impl ProviderCallSpend {
    pub(crate) fn started(&mut self) {
        self.started = true;
    }

    pub(crate) fn finish(mut self, usage: Option<&TokenUsage>) {
        self.started = false;
        let estimate = usage
            .and_then(price_usage)
            .ok_or(UsdBudgetError::UsageUnavailable)
            .and_then(|usage| {
                self.price
                    .estimate(usage)
                    .map_err(|_| UsdBudgetError::PricingUnavailable)
            });
        self.budget.charge(estimate);
    }
}

impl Drop for ProviderCallSpend {
    fn drop(&mut self) {
        if self.started {
            self.budget.charge(Err(UsdBudgetError::UsageUnavailable));
        }
    }
}

fn price_usage(usage: &TokenUsage) -> Option<PriceUsage> {
    let inclusive_input = usage.input_total().count()?.value();
    let fresh_input = usage.input_fresh().count()?.value();
    let cache_read = usage.cache_read().count()?.value();
    let remaining = inclusive_input
        .checked_sub(fresh_input)?
        .checked_sub(cache_read)?;
    let cache_write = usage
        .cache_write()
        .count()
        .map_or(remaining, |count| count.value());
    if cache_write != remaining {
        return None;
    }
    Some(PriceUsage {
        inclusive_input,
        fresh_input,
        cache_read,
        cache_write,
        output: usage.output().count()?.value(),
    })
}
