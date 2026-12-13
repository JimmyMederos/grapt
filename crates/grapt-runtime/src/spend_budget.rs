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
pub struct SpendBudget(watch::Sender<Ledger>);

/// What the allowance has spent, and what its calls in flight may still bill.
#[derive(Debug, Clone, Copy)]
struct Ledger {
    state: BudgetState,
    in_flight: InFlight,
}

/// Calls admitted and not yet settled. A call with no known ceiling admits
/// no other call beside it.
#[derive(Debug, Clone, Copy)]
struct InFlight {
    calls: u32,
    unbounded: u32,
    reserved: MoneyUsd,
}

impl Ledger {
    /// Admit one call whose bill is at most `ceiling`: alone, or when every
    /// call in flight billing its ceiling still leaves it under the limit.
    fn admit(&mut self, ceiling: Option<MoneyUsd>) -> Result<bool, UsdBudgetError> {
        let (limit, spent) = match self.state {
            BudgetState::Open { limit, spent } => (limit, spent),
            BudgetState::Stopped(error) => return Err(error),
        };
        let flight = &mut self.in_flight;
        let fits = flight.calls == 0
            || flight.unbounded == 0
                && ceiling.is_some_and(|ceiling| {
                    spent
                        .checked_add(flight.reserved)
                        .and_then(|total| total.checked_add(ceiling))
                        .is_ok_and(|total| total < limit.amount())
                });
        if fits {
            flight.calls += 1;
            match ceiling.map(|ceiling| flight.reserved.checked_add(ceiling)) {
                Some(Ok(reserved)) => flight.reserved = reserved,
                Some(Err(_)) | None => flight.unbounded += 1,
            }
        }
        Ok(fits)
    }

    fn release(&mut self, ceiling: Option<MoneyUsd>) {
        let flight = &mut self.in_flight;
        flight.calls = flight.calls.saturating_sub(1);
        let reserved = ceiling
            .and_then(|ceiling| MoneyUsd::new(flight.reserved.amount() - ceiling.amount()).ok());
        match reserved {
            Some(reserved) => flight.reserved = reserved,
            None => flight.unbounded = flight.unbounded.saturating_sub(1),
        }
        if flight.calls == 0 {
            *flight = InFlight::NONE;
        }
    }
}

impl InFlight {
    const NONE: Self = Self {
        calls: 0,
        unbounded: 0,
        reserved: MoneyUsd::ZERO,
    };
}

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
        Self(watch::Sender::new(Ledger {
            state: BudgetState::Open {
                limit,
                spent: MoneyUsd::ZERO,
            },
            in_flight: InFlight::NONE,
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
        self.0.send_modify(|ledger| {
            if let BudgetState::Open { limit, spent } = ledger.state {
                let limit = if maximum < limit { maximum } else { limit };
                ledger.state = BudgetState::update(limit, spent);
            }
        });
    }

    pub(crate) fn check(&self) -> Result<(), UsdBudgetError> {
        match self.0.borrow().state {
            BudgetState::Open { .. } => Ok(()),
            BudgetState::Stopped(error) => Err(error),
        }
    }

    /// Price one call of `target` at the service tier `opener` sends, then
    /// wait until the allowance can admit it beside the calls in flight. The
    /// wait borrows nothing, so any Send attempt future can await it.
    pub(crate) fn attempt(
        &self,
        target: &ResolvedModelTarget,
        request: &grapt_provider::ProviderRequest,
        opener: &grapt_provider::AttemptOpener,
    ) -> impl std::future::Future<Output = Result<ProviderCallSpend, UsdBudgetError>> + Send + 'static
    {
        let priced = self.price(target, request, opener);
        let budget = self.clone();
        async move {
            let (price, ceiling) = priced?;
            budget.reserve(ceiling).await?;
            Ok(ProviderCallSpend {
                budget,
                price,
                ceiling,
                started: false,
            })
        }
    }

    fn price(
        &self,
        target: &ResolvedModelTarget,
        request: &grapt_provider::ProviderRequest,
        opener: &grapt_provider::AttemptOpener,
    ) -> Result<(CatalogPrice, Option<MoneyUsd>), UsdBudgetError> {
        self.check()?;
        let service_tier = opener.service_tier();
        let price = match request.family() {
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
        // Encoded bytes bound the input tokens a request can bill.
        let ceiling = grapt_provider::RequestEncoding::default()
            .estimate(request)
            .ok()
            .and_then(|input| price.worst_case(input).ok().flatten());
        Ok((price, ceiling))
    }

    /// Wait until one call billing at most `ceiling` is admitted, or the
    /// allowance stops. Each settle or charge wakes the wait to check again.
    async fn reserve(&self, ceiling: Option<MoneyUsd>) -> Result<(), UsdBudgetError> {
        let mut settled = self.0.subscribe();
        loop {
            let mut admitted = Ok(false);
            self.0.send_if_modified(|ledger| {
                admitted = ledger.admit(ceiling);
                admitted == Ok(true)
            });
            if admitted? {
                return Ok(());
            }
            // This allowance owns the sender, so the channel cannot close.
            let _ = settled.changed().await;
        }
    }

    fn release(&self, ceiling: Option<MoneyUsd>) {
        self.0.send_modify(|ledger| ledger.release(ceiling));
    }

    fn charge(&self, estimate: Result<MoneyUsd, UsdBudgetError>) {
        self.0.send_modify(|ledger| {
            if let BudgetState::Open { limit, spent } = ledger.state {
                ledger.state = match estimate.and_then(|cost| {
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

/// A call's admission: its charge when the Step has an allowance, or why not.
pub(crate) type Admission =
    Result<Option<ProviderCallSpend>, crate::attempt_admission::AttemptAdmissionRefusal>;

/// Admit one call of `target` against the Step's allowance, when it has one.
pub(crate) fn admit(
    budget: Option<&SpendBudget>,
    target: &ResolvedModelTarget,
    request: &grapt_provider::ProviderRequest,
    opener: &grapt_provider::AttemptOpener,
) -> impl std::future::Future<Output = Admission> + Send + 'static {
    let pending = budget.map(|budget| budget.attempt(target, request, opener));
    async move {
        let Some(pending) = pending else {
            return Ok(None);
        };
        pending.await.map(Some).map_err(|error| {
            crate::attempt_admission::AttemptAdmissionRefusal::PlanRefused {
                detail: error.to_string(),
            }
        })
    }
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
    /// What this call reserved; released when it settles or is dropped.
    ceiling: Option<MoneyUsd>,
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
        self.budget.release(self.ceiling);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn budget(limit: f64) -> Result<SpendBudget, &'static str> {
        Ok(SpendBudget::new(UsdLimit::new(limit).ok_or("limit")?))
    }

    fn usd(amount: f64) -> Result<Option<MoneyUsd>, grapt_types::MoneyError> {
        MoneyUsd::new(amount).map(Some)
    }

    /// The call in flight settles: it bills `cost`, then frees its place.
    fn settle(budget: &SpendBudget, cost: f64, ceiling: Option<MoneyUsd>) -> TestResult {
        budget.charge(Ok(MoneyUsd::new(cost)?));
        budget.release(ceiling);
        Ok(())
    }

    #[tokio::test]
    async fn a_lone_call_is_admitted_even_when_its_ceiling_passes_a_tiny_limit() -> TestResult {
        let budget = budget(0.006)?;
        let ceiling = usd(0.58)?;
        tokio::time::timeout(Duration::from_secs(1), budget.reserve(ceiling)).await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_concurrent_call_waits_for_the_one_in_flight_and_stops_with_it() -> TestResult {
        let budget = budget(0.006)?;
        let ceiling = usd(0.58)?;
        budget.reserve(ceiling).await?;
        let mut second = Box::pin(budget.reserve(ceiling));
        let waited = tokio::time::timeout(Duration::from_millis(50), &mut second).await;
        assert!(
            waited.is_err(),
            "a second call launched beside an uncharged one"
        );
        // Once the first settles under the limit, the second goes alone.
        settle(&budget, 0.001, ceiling)?;
        tokio::time::timeout(Duration::from_secs(1), &mut second).await??;
        // A third waits on the second, which spends the rest: it stops.
        let third = budget.reserve(ceiling);
        settle(&budget, 0.005, ceiling)?;
        let stopped = tokio::time::timeout(Duration::from_secs(1), third).await?;
        assert!(
            matches!(stopped, Err(UsdBudgetError::Exceeded { .. })),
            "{stopped:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn calls_whose_ceilings_fit_together_run_side_by_side() -> TestResult {
        let budget = budget(10.0)?;
        let ceiling = usd(2.0)?;
        for _ in 0..4 {
            tokio::time::timeout(Duration::from_secs(1), budget.reserve(ceiling)).await??;
        }
        let fifth = tokio::time::timeout(Duration::from_millis(50), budget.reserve(ceiling)).await;
        assert!(fifth.is_err(), "a fifth $2 ceiling passed the $10 limit");
        // A call with no known ceiling never runs beside another.
        settle(&budget, 0.0, ceiling)?;
        let unbounded = tokio::time::timeout(Duration::from_millis(50), budget.reserve(None)).await;
        assert!(unbounded.is_err(), "an unbounded call ran beside others");
        Ok(())
    }
}
