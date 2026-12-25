//! One run's USD limit, shared by coding attempts and compaction calls.
use grapt_connections::catalog::pricing::{CatalogPrice, PriceUsage};
use grapt_connections::catalog::refresh::Cached;
use grapt_provider::{AttemptFragment, ProtocolFamily, ProviderFailureClass, TokenUsage};
use grapt_types::{MessageId, MoneyUsd, ResolvedModelTarget, UsdLimit};
use std::sync::{Arc, Weak};
use tokio::sync::watch;

mod optional;
pub use optional::OptionalSpend;

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq)]
pub enum UsdBudgetError {
    #[error("USD budget reached: estimated spend ${spent} reached the ${limit} limit",
        spent = .spent.amount(), limit = .limit.amount().amount())]
    Exceeded { limit: UsdLimit, spent: MoneyUsd },
    #[error("The selected model has no catalog USD price. Choose an API model with catalog rates to enforce a budget.")]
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
pub struct SpendBudget(
    Arc<watch::Sender<Ledger>>,
    /// The one input whose turn may inherit it; `None` for any.
    Option<MessageId>,
    Option<Arc<Cached>>,
);

/// The allowance of a run that ended. It can be rejoined for as long as a
/// child still spends from it, and is not kept alive for that.
#[derive(Debug, Clone)]
pub struct EndedSpendBudget(Weak<watch::Sender<Ledger>>, Option<Arc<Cached>>);

impl EndedSpendBudget {
    pub fn rejoin(&self) -> Option<SpendBudget> {
        self.0
            .upgrade()
            .map(|ledger| SpendBudget(ledger, None, self.1.clone()))
    }
}

/// What the allowance has spent, and what its calls in flight may still bill.
#[derive(Debug, Clone, Copy)]
struct Ledger {
    state: BudgetState,
    in_flight: InFlight,
}

/// Fixed-point pico-dollars per USD (`10^-12` USD) for exact reserve/release
/// arithmetic without IEEE-754 subtraction drift.
const PICOS_PER_USD: f64 = 1_000_000_000_000.0;
const MAX_PICOS_USD: f64 = 1_000_000_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reservation {
    Bounded(u128),
    Unbounded,
}

fn ceiling_picos(ceiling: MoneyUsd) -> Option<u128> {
    let amount = ceiling.amount();
    if !(0.0..=MAX_PICOS_USD).contains(&amount) {
        return None;
    }
    let scaled = (amount * PICOS_PER_USD).ceil();
    if !scaled.is_finite() || scaled < 0.0 {
        return None;
    }
    Some(scaled as u128)
}

fn picos_to_usd(picos: u128) -> Result<MoneyUsd, grapt_types::MoneyError> {
    MoneyUsd::new(picos as f64 / PICOS_PER_USD)
}

/// Calls admitted and not yet settled. A call with no known ceiling admits
/// no other call beside it.
#[derive(Debug, Clone, Copy)]
struct InFlight {
    calls: u32,
    unbounded: u32,
    reserved_picos: u128,
}

impl Ledger {
    /// Admit one call whose bill is at most `ceiling`: alone, or when every
    /// call in flight billing its ceiling still leaves it under the limit.
    fn admit(&mut self, ceiling: Option<MoneyUsd>) -> Result<Option<Reservation>, UsdBudgetError> {
        let (limit, spent) = match self.state {
            BudgetState::Open { limit, spent } => (limit, spent),
            BudgetState::Stopped(error) => return Err(error),
        };
        let flight = &mut self.in_flight;
        let next = ceiling.and_then(ceiling_picos).and_then(|picos| {
            flight
                .reserved_picos
                .checked_add(picos)
                .map(|total| (picos, total))
        });
        let fits = flight.calls == 0
            || flight.unbounded == 0
                && next.is_some_and(|(_, total_picos)| {
                    picos_to_usd(total_picos)
                        .and_then(|reserved| spent.checked_add(reserved))
                        .is_ok_and(|total| total < limit.amount())
                });
        if !fits {
            return Ok(None);
        }
        flight.calls += 1;
        let reservation = match next {
            Some((picos, total_picos)) => {
                flight.reserved_picos = total_picos;
                Reservation::Bounded(picos)
            }
            None => {
                flight.unbounded += 1;
                Reservation::Unbounded
            }
        };
        Ok(Some(reservation))
    }

    fn release(&mut self, reservation: Reservation) {
        let flight = &mut self.in_flight;
        flight.calls = flight.calls.saturating_sub(1);
        match reservation {
            Reservation::Bounded(picos) => {
                flight.reserved_picos = flight.reserved_picos.saturating_sub(picos);
            }
            Reservation::Unbounded => {
                flight.unbounded = flight.unbounded.saturating_sub(1);
            }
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
        reserved_picos: 0,
    };
}

/// One execution's inherited allowance and the allowance its current chain
/// publishes to children. The owner drops the scope with its prompt custody.
#[derive(Debug, Clone)]
pub struct SpendBudgetScope {
    inherited: Option<SpendBudget>,
    active: watch::Sender<Option<SpendBudget>>,
    cached_catalog: Option<Arc<Cached>>,
}

impl SpendBudgetScope {
    pub fn new(inherited: Option<SpendBudget>) -> Self {
        let cached_catalog = inherited.as_ref().and_then(|budget| budget.2.clone());
        Self {
            inherited,
            active: watch::Sender::new(None),
            cached_catalog,
        }
    }

    pub fn with_catalog(mut self, cached_catalog: Option<Arc<Cached>>) -> Self {
        if let Some(budget) = &mut self.inherited {
            budget.2 = cached_catalog.clone();
        }
        self.cached_catalog = cached_catalog;
        self
    }

    pub fn active(&self) -> Option<SpendBudget> {
        self.active.borrow().clone()
    }

    /// What the turn `input` opens inherits. An execution may go on to open
    /// the turn of a prompt sent behind its own input.
    pub(crate) fn inherited(&self, input: &MessageId) -> Option<SpendBudget> {
        let SpendBudget(ledger, only, catalog) = self.inherited.as_ref()?;
        let inherits = only.as_ref().is_none_or(|only| only == input);
        inherits.then(|| {
            SpendBudget(
                Arc::clone(ledger),
                None,
                self.cached_catalog.clone().or_else(|| catalog.clone()),
            )
        })
    }

    /// Let the turn `input` opens or joins spend from the allowance it
    /// inherits, within any limit already set there. A record delivered with
    /// a wake may open the turn ahead of the wake's own input.
    fn inherit(&self, input: &MessageId, budget: &mut Option<SpendBudget>) {
        let Some(inherited) = self.inherited(input) else {
            return;
        };
        let own = budget.as_ref().filter(|own| **own != inherited);
        // A turn that is out of money stays so.
        if let Ok(limit) = own.map(SpendBudget::limit).transpose() {
            *budget = Some(inherited);
            SpendBudget::apply_limit(budget, limit, self.cached_catalog.clone());
        }
    }

    fn publish(&self, budget: Option<SpendBudget>) {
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
    #[cfg(test)]
    pub(crate) fn new(limit: UsdLimit) -> Self {
        Self::new_with_catalog(limit, None)
    }

    fn new_with_catalog(limit: UsdLimit, cached_catalog: Option<Arc<Cached>>) -> Self {
        Self(
            Arc::new(watch::Sender::new(Ledger {
                state: BudgetState::Open {
                    limit,
                    spent: MoneyUsd::ZERO,
                },
                in_flight: InFlight::NONE,
            })),
            None,
            cached_catalog,
        )
    }

    /// What a turn spends from once `input`, sent with `limit`, opens or
    /// joins it.
    pub(crate) fn admit_input(
        budget: &mut Option<Self>,
        scope: Option<&SpendBudgetScope>,
        input: &MessageId,
        limit: Option<UsdLimit>,
    ) {
        if let Some(scope) = scope {
            scope.inherit(input, budget);
        }
        let catalog = scope.and_then(|scope| scope.cached_catalog.clone());
        Self::apply_limit(budget, limit, catalog);
        if let Some(scope) = scope {
            scope.publish(budget.clone());
        }
    }

    fn apply_limit(
        budget: &mut Option<Self>,
        limit: Option<UsdLimit>,
        catalog: Option<Arc<Cached>>,
    ) {
        if let Some(limit) = limit {
            match budget {
                Some(budget) => {
                    budget.constrain(limit);
                    if budget.2.is_none() {
                        budget.2 = catalog;
                    }
                }
                None => *budget = Some(Self::new_with_catalog(limit, catalog)),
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
        self.limit().map(|_| ())
    }

    /// The whole limit this allowance spends under, or why it stopped.
    pub fn limit(&self) -> Result<UsdLimit, UsdBudgetError> {
        match self.0.borrow().state {
            BudgetState::Open { limit, .. } => Ok(limit),
            BudgetState::Stopped(error) => Err(error),
        }
    }

    /// This allowance for the turn `input` opens, and no later one.
    pub fn only_for(self, input: MessageId) -> Self {
        Self(self.0, Some(input), self.2)
    }

    pub fn ended(&self) -> EndedSpendBudget {
        EndedSpendBudget(Arc::downgrade(&self.0), self.2.clone())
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
            let reservation = budget.reserve(ceiling).await?;
            Ok(ProviderCallSpend {
                budget,
                price,
                reservation,
                started: false,
            })
        }
    }

    fn lookup_price(
        &self,
        family: ProtocolFamily,
        provider: &str,
        model: &str,
        service_tier: Option<&str>,
    ) -> Result<CatalogPrice, UsdBudgetError> {
        match family {
            ProtocolFamily::ChatGptCodex => Err(UsdBudgetError::PricingUnavailable),
            ProtocolFamily::GoogleGemini
            | ProtocolFamily::CohereChat
            | ProtocolFamily::VertexGemini
            | ProtocolFamily::OpenAiResponses
            | ProtocolFamily::AnthropicMessages
            | ProtocolFamily::VertexAnthropic
            | ProtocolFamily::OpenAiCompatible
            | ProtocolFamily::BedrockConverse
            | ProtocolFamily::WatsonxChat => {
                CatalogPrice::lookup(self.2.as_deref(), provider, model, service_tier)
                    .map_err(|_| UsdBudgetError::PricingUnavailable)
            }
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
        let price = self
            .lookup_price(
                request.family(),
                target.provider().as_str(),
                target.model().as_str(),
                service_tier.map(grapt_provider::ServiceTier::as_str),
            )
            .inspect_err(|error| self.charge(Err(*error)))?;
        // Encoded bytes bound the input tokens a request can bill.
        let ceiling = grapt_provider::RequestEncoding::default()
            .estimate(request)
            .ok()
            .and_then(|input| price.worst_case(input).ok().flatten());
        Ok((price, ceiling))
    }

    /// Wait until one call billing at most `ceiling` is admitted, or the
    /// allowance stops. Each settle or charge wakes the wait to check again.
    async fn reserve(&self, ceiling: Option<MoneyUsd>) -> Result<Reservation, UsdBudgetError> {
        let mut settled = self.0.subscribe();
        loop {
            let mut admitted = Ok(None);
            self.0.send_if_modified(|ledger| {
                admitted = ledger.admit(ceiling);
                matches!(admitted, Ok(Some(_)))
            });
            if let Some(reservation) = admitted? {
                return Ok(reservation);
            }
            // This allowance owns the sender, so the channel cannot close.
            let _ = settled.changed().await;
        }
    }

    fn release(&self, reservation: Reservation) {
        self.0.send_modify(|ledger| ledger.release(reservation));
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
/// cannot authorize a retry whose spend would be unknown. A refusal that shows
/// the model never ran bills nothing, so its retry keeps the allowance.
#[derive(Debug)]
pub(crate) struct ProviderCallSpend {
    budget: SpendBudget,
    price: CatalogPrice,
    /// What this call reserved; released when it settles or is dropped.
    reservation: Reservation,
    started: bool,
}

/// A refusal seen beside a fragment: before the request left, or as the
/// response's status.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CallRefusal {
    pub(crate) unsent: bool,
    pub(crate) status: Option<u16>,
}

impl CallRefusal {
    /// Whether the refusal shows the model never ran. A 408, a proxy's 499, or
    /// a 5xx other than an overload may follow generation the provider bills.
    fn unbilled(self) -> bool {
        self.unsent
            || self
                .status
                .is_some_and(|status| matches!(status, 400..=407 | 409..=498 | 503 | 529))
    }
}

/// Whether the provider has answered one call with anything but a refusal.
#[derive(Debug, Default)]
pub(crate) struct CallBilling {
    answered: bool,
}

impl CallBilling {
    /// Whether this fragment is a refusal that billed nothing: it came before
    /// any answer. `generated` reports output no fragment carries, such as a
    /// hidden reasoning item.
    pub(crate) fn unbilled(
        &mut self,
        fragment: Option<&AttemptFragment>,
        refusal: CallRefusal,
        generated: bool,
    ) -> bool {
        self.answered |= generated;
        // A server can also report its rate limit inside a 200 stream.
        let limited = matches!(
            fragment,
            Some(AttemptFragment::ProviderFailure {
                class: ProviderFailureClass::RateLimit { .. },
                ..
            })
        );
        let unbilled = !self.answered && (limited || refusal.unbilled());
        self.answered |= !matches!(fragment, None | Some(AttemptFragment::AttemptOpened));
        unbilled
    }
}

impl ProviderCallSpend {
    pub(crate) fn started(&mut self) {
        self.started = true;
    }

    /// Follow one fragment of the call, returning the charge while it is still
    /// owed: a terminal settles it, and a refusal that billed nothing drops it.
    pub(crate) fn observe(
        mut self,
        fragment: Option<&AttemptFragment>,
        unbilled: bool,
    ) -> Option<Self> {
        if unbilled {
            self.started = false;
            return None;
        }
        if let Some(AttemptFragment::ProviderTerminal { usage, .. }) = fragment {
            self.finish(usage.as_ref());
            return None;
        }
        Some(self)
    }

    fn finish(mut self, usage: Option<&TokenUsage>) {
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
        self.budget.release(self.reservation);
    }
}

/// `usage` as catalog rates bill it, when the provider reported all of it.
pub fn price_usage(usage: &TokenUsage) -> Option<PriceUsage> {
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
    // What the provider did not attribute to a lifetime stays in the total.
    let written =
        |field: &grapt_types::usage::UsageField| field.count().map_or(0, |count| count.value());
    let cache_write_1h = written(usage.cache_write_1h());
    if written(usage.cache_write_5m()).checked_add(cache_write_1h)? > cache_write {
        return None;
    }
    Some(PriceUsage {
        inclusive_input: Some(inclusive_input),
        fresh_input,
        cache_read,
        cache_write: cache_write - cache_write_1h,
        cache_write_1h,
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
    fn settle(budget: &SpendBudget, cost: f64, reservation: Reservation) -> TestResult {
        budget.charge(Ok(MoneyUsd::new(cost)?));
        budget.release(reservation);
        Ok(())
    }

    #[test]
    fn an_allowance_for_one_input_leaves_later_turns_their_own() -> TestResult {
        let (wake, prompt) = ("msg_wake".parse()?, "msg_prompt".parse()?);
        let shared = budget(1.0)?;
        let scope = SpendBudgetScope::new(Some(shared.clone().only_for(wake)));
        assert_eq!(scope.inherited(&prompt), None);
        let wake = "msg_wake".parse()?;
        assert_eq!(scope.inherited(&wake), Some(shared.clone()));
        // A child's covers every prompt it is sent.
        let child = SpendBudgetScope::new(scope.inherited(&wake));
        assert_eq!(child.inherited(&prompt), Some(shared));
        Ok(())
    }

    /// A command's record opens the turn its wake then joins.
    #[test]
    fn a_wake_that_joins_its_turn_still_spends_from_the_allowance_it_inherits() -> TestResult {
        let (record, wake) = ("msg_record".parse()?, "msg_wake".parse()?);
        let (whole, less) = (UsdLimit::new(1.0), UsdLimit::new(0.5));
        for (opened_with, left) in [(None, whole), (less, less)] {
            let shared = budget(1.0)?;
            let only = shared.clone().only_for("msg_wake".parse()?);
            let scope = SpendBudgetScope::new(Some(only));
            let mut turn = None;
            SpendBudget::admit_input(&mut turn, Some(&scope), &record, opened_with);
            assert!(turn.as_ref() != Some(&shared));
            SpendBudget::admit_input(&mut turn, Some(&scope), &wake, whole);
            assert_eq!(turn, Some(shared.clone()));
            assert_eq!(scope.active(), Some(shared.clone()));
            assert_eq!(shared.limit().ok(), left);
        }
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
        let first = budget.reserve(ceiling).await?;
        let mut second = Box::pin(budget.reserve(ceiling));
        let waited = tokio::time::timeout(Duration::from_millis(50), &mut second).await;
        assert!(
            waited.is_err(),
            "a second call launched beside an uncharged one"
        );
        // Once the first settles under the limit, the second goes alone.
        settle(&budget, 0.001, first)?;
        let second = tokio::time::timeout(Duration::from_secs(1), &mut second).await??;
        // A third waits on the second, which spends the rest: it stops.
        let third = budget.reserve(ceiling);
        settle(&budget, 0.005, second)?;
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
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(
                tokio::time::timeout(Duration::from_secs(1), budget.reserve(ceiling)).await??,
            );
        }
        let fifth = tokio::time::timeout(Duration::from_millis(50), budget.reserve(ceiling)).await;
        assert!(fifth.is_err(), "a fifth $2 ceiling passed the $10 limit");
        // A call with no known ceiling never runs beside another.
        settle(&budget, 0.0, held.pop().ok_or("held reservation")?)?;
        let unbounded = tokio::time::timeout(Duration::from_millis(50), budget.reserve(None)).await;
        assert!(unbounded.is_err(), "an unbounded call ran beside others");
        Ok(())
    }

    #[test]
    fn a_calls_cache_writes_are_charged_at_the_lifetime_each_asked_for() -> TestResult {
        use grapt_types::usage::UsageField;
        let field = |count| grapt_types::TokenCount::new(count).map(UsageField::reported);
        let price = CatalogPrice::bundled("anthropic", "claude-opus-5-5", None)?;
        // 2 fresh, 10 000 written and 5 out: $4, $5 or $8, and $20 a million.
        for (five_minutes, hour, expected) in [
            (None, None, Some(0.050_108)),
            (Some(10_000), Some(0), Some(0.050_108)),
            (Some(0), Some(10_000), Some(0.080_108)),
            (None, Some(10_000), Some(0.080_108)),
            (Some(4_000), Some(6_000), Some(0.068_108)),
            // An unattributed remainder is priced as any other write.
            (None, Some(6_000), Some(0.068_108)),
            // More than was written: no estimate, never a cheaper one.
            (Some(6_000), Some(6_000), None),
        ] {
            let part = |count: Option<u64>| count.map_or(Ok(UsageField::ABSENT), &field);
            let usage = TokenUsage::new(
                field(10_002)?,
                field(2)?,
                field(5)?,
                UsageField::ABSENT,
                field(0)?,
                field(10_000)?,
                UsageField::ABSENT,
            )
            .with_cache_write_breakdown(part(five_minutes)?, part(hour)?);
            let cost = price_usage(&usage)
                .map(|usage| price.estimate(usage))
                .transpose()?;
            let close = match (cost, expected) {
                (Some(cost), Some(expected)) => (cost.amount() - expected).abs() < 1e-12,
                (cost, expected) => cost.is_none() && expected.is_none(),
            };
            assert!(close, "{five_minutes:?}+{hour:?}: {cost:?}");
        }
        Ok(())
    }

    /// Only a refusal that shows the model never ran leaves the allowance open.
    #[tokio::test]
    async fn a_refused_call_bills_nothing_and_an_unknown_spend_still_stops() -> TestResult {
        let price = CatalogPrice::bundled("openai", "gpt-5.6", None)?;
        let limited = AttemptFragment::ProviderFailure {
            class: ProviderFailureClass::RateLimit { retry_after: None },
            classification: None,
            diagnostic: None,
            message: String::new(),
            state: grapt_provider::AdapterState::none(),
        };
        let opened = AttemptFragment::AttemptOpened;
        let text = AttemptFragment::TextOpened {
            block: grapt_provider::BlockOrdinal::new(0),
            state: grapt_provider::AdapterState::none(),
        };
        for (fragments, status, generated, open) in [
            (vec![&opened], Some(429), false, true),
            (vec![&opened], Some(529), false, true),
            (vec![&opened, &limited], None, false, true),
            (vec![&opened], Some(499), false, false),
            (vec![&opened], Some(504), false, false),
            (vec![&opened, &text, &limited], None, false, false),
            (vec![&opened, &limited], None, true, false),
        ] {
            let budget = budget(1.0)?;
            let mut spend = Some(ProviderCallSpend {
                reservation: budget.reserve(None).await?,
                budget: budget.clone(),
                price: price.clone(),
                started: true,
            });
            let mut billing = CallBilling::default();
            for fragment in &fragments {
                let refusal = CallRefusal {
                    unsent: false,
                    status,
                };
                let unbilled = billing.unbilled(Some(fragment), refusal, generated);
                spend = spend.and_then(|spend| spend.observe(Some(fragment), unbilled));
            }
            drop(spend);
            assert_eq!(budget.check().is_ok(), open, "{status:?} {fragments:?}");
            assert_eq!(budget.0.borrow().in_flight.calls, 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn repeated_fractional_reserves_and_releases_never_drift_or_leak() -> TestResult {
        let budget = budget(1.0)?;
        let take = |amount: Option<MoneyUsd>| {
            let budget = budget.clone();
            async move {
                Ok::<_, Box<dyn std::error::Error>>(
                    tokio::time::timeout(Duration::from_secs(1), budget.reserve(amount)).await??,
                )
            }
        };
        let anchor = take(usd(0.05)?).await?;
        for _ in 0..50 {
            let a = take(usd(0.3)?).await?;
            let b = take(usd(0.6)?).await?;
            budget.release(b);
            budget.release(a);
            let c = take(usd(0.1)?).await?;
            let d = take(usd(0.2)?).await?;
            let e = take(usd(0.3)?).await?;
            budget.release(e);
            budget.release(c);
            budget.release(d);
            let flight = budget.0.borrow().in_flight;
            assert_eq!(
                (flight.calls, flight.unbounded, flight.reserved_picos),
                (1, 0, 50_000_000_000)
            );
        }
        // $0.05 anchor + $0.94 still fits under $1.0 with zero leaked reservation.
        let near_cap = take(usd(0.94)?).await?;
        budget.release(near_cap);
        budget.release(anchor);
        let unbounded = take(None).await?;
        budget.release(unbounded);
        let flight = budget.0.borrow().in_flight;
        assert_eq!(
            (flight.calls, flight.unbounded, flight.reserved_picos),
            (0, 0, 0)
        );
        Ok(())
    }

    #[test]
    fn budget_prices_models_from_cached_catalog_and_refuses_unpriced() -> TestResult {
        let raw = br#"{"anthropic":{"id":"anthropic","models":{"claude-cached-only":{"id":"claude-cached-only","cost":{"input":3,"output":15}}}}}"#;
        let cached = Arc::new(Cached::fetched(raw, None, 1)?);
        let scope = SpendBudgetScope::new(None).with_catalog(Some(cached));
        let mut turn = None;
        SpendBudget::admit_input(
            &mut turn,
            Some(&scope),
            &"msg_1".parse()?,
            UsdLimit::new(1.0),
        );
        let active = turn.ok_or("active budget")?;
        let family = ProtocolFamily::AnthropicMessages;
        assert!(active
            .lookup_price(family, "anthropic", "claude-cached-only", None)
            .is_ok());
        assert_eq!(
            active
                .lookup_price(family, "anthropic", "claude-unpriced", None)
                .err(),
            Some(UsdBudgetError::PricingUnavailable)
        );
        Ok(())
    }
}
