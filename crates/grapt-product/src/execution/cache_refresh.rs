//! Keeps the prompt a Session sent last cached while nothing extends it.
//!
//! Three waits can outlast the cache lifetime a Session was pinned to: for a
//! background command it is parked on, for a call its running turn made, and
//! for the end of the very answer the prompt asked for, since a lifetime counts
//! from when its request began. The request that follows would then write the
//! whole conversation to the cache again. Reading it just before it expires
//! restarts that lifetime for far less.
//!
//! Each read is the Session's last request with one output token: the same
//! route, tools, instructions, messages and markers, proven by comparing the
//! staged request with the first one before a byte is sent. It is made only
//! once the provider has said how much of that request is cached. Nothing it
//! answers enters the conversation or reaches a client. It is billed, so it is
//! recorded as its own accounting fact, charged to the turn's allowance, and
//! repeated only while all reads of one prompt together cost less than one
//! expiry, whichever of those waits they were made in.
//!
//! Dropping the future at any point closes the connection and frees its place
//! on the transport. A read cut that way counts at its ceiling.
use std::time::Duration;

use grapt_connections::catalog::pricing::{
    anthropic_fallback_cache_refresh, supports_unpriced_cache_refresh, CacheRefreshPlan,
    CachedPrompt, CatalogPrice, CatalogPriceError,
};
use grapt_provider::{MaxOutputTokens, ProviderRequest, ThinkingConfig, TokenUsage};
use grapt_runtime::{OptionalSpend, RefreshAnswer};
use grapt_store::event::cache_refresh::{self, RefreshEnded, RefreshStarted};
use grapt_store::event::session_message::UsageObservedFact;
use grapt_types::request_cache::RequestCacheFingerprint;
use grapt_types::{MoneyUsd, PromptCacheTtl, UsageObservationPhase};

use super::inbox_access::InboxAccessError;
use super::location::PreparationError;
use super::*;
use crate::background_shell::{KeptPrompt, Reads, TurnPrompt};

/// The longest one read may wait for its place, its answer and its end.
const CALL_BOUND: Duration = Duration::from_secs(30);
/// The most reads of one prompt, whatever the catalog says they save.
const MAX_REFRESHES: usize = 24;
/// Cautious cap when refreshing an unpriced Anthropic-family model using
/// relative cache ratios (30 min for 5m TTL, 6 h for 1h TTL).
const MAX_UNPRICED_REFRESHES: usize = 6;

/// What a Session's next request waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// The rest of an answer to the running turn, or a call it made.
    Turn,
    /// A background command, with no turn running.
    Command,
}

impl std::fmt::Display for Wait {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Turn => "its turn runs",
            Self::Command => "it waits for a background command",
        })
    }
}

/// When to read an entry again: before it expires by more than [`CALL_BOUND`],
/// so a read that takes that long to begin still finds it.
const fn refresh_after(ttl: PromptCacheTtl) -> Duration {
    match ttl {
        PromptCacheTtl::FiveMinutes => Duration::from_secs(4 * 60 + 25),
        PromptCacheTtl::OneHour => Duration::from_secs(55 * 60),
    }
}

/// How long an entry stays cached after the request that last read it began.
const fn lifetime(ttl: PromptCacheTtl) -> Duration {
    match ttl {
        PromptCacheTtl::FiveMinutes => Duration::from_secs(5 * 60),
        PromptCacheTtl::OneHour => Duration::from_secs(60 * 60),
    }
}

/// Why a prompt is left to expire though reading it may pay.
#[derive(Debug, thiserror::Error)]
enum CacheRefreshError {
    #[error("{0}")]
    Preparation(#[from] PreparationError),
    #[error("{0}")]
    Children(#[from] crate::providers::capacity::CapacityError),
    #[error("{0}")]
    Price(#[from] CatalogPriceError),
    #[error("{0}")]
    Money(#[from] grapt_types::MoneyError),
    #[error("{0}")]
    Authority(#[from] grapt_runtime::PlanRefusal),
    #[error("{0}")]
    Capacity(#[from] grapt_provider::CodexError),
    #[error("{0}")]
    Open(#[from] grapt_provider::AttemptOpenRefusal),
    #[error("{0}")]
    Record(#[from] InboxAccessError<grapt_store::WriteError>),
    #[error("an identity could not be minted")]
    Identity,
    #[error("the request would no longer match the cached one")]
    Changed,
    #[error("no answer within {CALL_BOUND:?}")]
    Deadline(#[from] tokio::time::error::Elapsed),
    #[error("the provider refused it: {0}")]
    Refused(String),
    #[error("what it billed is unknown: {0}")]
    Unknown(String),
}

/// One read staged on the wire, not yet sent.
struct Staged {
    attempt: PhysicalAttemptId,
    reader: grapt_provider::AttemptReader,
    price: Option<CatalogPrice>,
    started: RefreshStarted,
    spend: Option<OptionalSpend>,
}

/// Pricing basis for one candidate refresh read.
enum RefreshPricing {
    Priced(CatalogPrice),
    UnpricedAnthropic,
}

/// Payoff decision for one candidate refresh read.
enum Payoff {
    Stop,
    Priced(MoneyUsd),
    Unpriced,
}

/// Outcome of staging one refresh call.
enum Stage {
    Ready(Box<Staged>),
    /// No later wait on this prompt can refresh it either.
    Stop,
    /// Another in-flight call holds budget room; wait for it to settle.
    BudgetBusy(MoneyUsd),
}

/// What one completed refresh call billed and whether it missed the cache.
struct ReadOutcome {
    billed: MoneyUsd,
    missed: bool,
}

/// Whether another read of one prompt is still allowed.
const fn may_refresh(reads: Reads) -> bool {
    !reads.over && reads.count < MAX_REFRESHES
}

impl LiveExecutor {
    /// Keep the prompt `session` parked with cached.
    pub(crate) async fn keep_prompt_cached(&self, session: &SessionId, kept: &KeptPrompt) {
        self.keep_cached(session, kept, Wait::Command).await;
    }

    /// Run the wake, keeping the prompt its turn sent last cached meanwhile.
    pub(super) async fn wake_cached(
        &self,
        session: &SessionId,
        cancelled: &mut tokio::sync::watch::Receiver<bool>,
    ) -> (Result<WakeOutcome, grapt_runtime::CoordinatorError>, bool) {
        let prompt = self.principals.prompt(session);
        tokio::select! {
            biased;
            woke = self.wake_task(session, cancelled) => woke,
            never = Box::pin(self.follow_turn(session, prompt)) => match never {},
        }
    }

    /// Each request the turn sends takes the place of the one before it, and
    /// preparing it drops that one, with a read of it that is out.
    async fn follow_turn(
        &self,
        session: &SessionId,
        prompt: Option<TurnPrompt>,
    ) -> std::convert::Infallible {
        let Some(prompt) = prompt else {
            return std::future::pending().await;
        };
        let mut sent = prompt.subscribe();
        loop {
            let kept = sent.borrow_and_update().clone();
            let keep = async {
                if let Some(kept) = &kept {
                    self.keep_cached(session, kept, Wait::Turn).await;
                }
                std::future::pending::<()>().await;
            };
            tokio::select! {
                biased;
                changed = sent.changed() => if changed.is_err() {
                    return std::future::pending().await;
                },
                () = keep => {}
            }
        }
    }

    /// Nothing more is spent on the prompt of `session`'s running turn.
    pub(super) fn stop_refreshing(&self, session: &SessionId) {
        if let Some(prompt) = self.principals.prompt(session) {
            drop(prompt.take());
        }
    }

    /// Read `kept` again and again just before it expires, for as long as that
    /// is the cheaper choice. A read that fails is the last.
    async fn keep_cached(&self, session: &SessionId, kept: &KeptPrompt, wait: Wait) {
        let kept_up = self.refresh_while_it_pays(session, kept, wait).await;
        kept.reads().over = true;
        if let Err(error) = kept_up {
            grapt_extensions::server_log::warn(format_args!(
                "session {session}: its cached prompt may expire while {wait}: {error}"
            ));
        }
    }

    /// Resolves when a prompt last read `elapsed` ago is to be read again.
    async fn due(&self, ttl: PromptCacheTtl, wait: Wait, elapsed: Duration) {
        #[cfg(feature = "loopback-provider-testkit")]
        if self.due_in_testkit(wait, elapsed).await {
            return;
        }
        #[cfg(not(feature = "loopback-provider-testkit"))]
        let _ = wait;
        tokio::time::sleep(refresh_after(ttl).saturating_sub(elapsed)).await;
    }

    /// Whether a fixture stood in for the minutes a read waits. A parked
    /// Session's is due after a shorter interval, and a turn's each time the
    /// fixture leaves a permit in the service's folder.
    #[cfg(feature = "loopback-provider-testkit")]
    async fn due_in_testkit(&self, wait: Wait, elapsed: Duration) -> bool {
        match wait {
            Wait::Command => {
                let interval = std::env::var("GRAPT_TESTKIT_CACHE_REFRESH_MS").ok();
                let Some(interval) = interval.and_then(|raw| raw.parse().ok()) else {
                    return false;
                };
                let interval = Duration::from_millis(interval);
                tokio::time::sleep(interval.saturating_sub(elapsed)).await;
            }
            Wait::Turn => {
                if std::env::var_os("GRAPT_TESTKIT_CACHE_REFRESH_PERMITS").is_none() {
                    return false;
                }
                let permit = self.location.service_root.join("cache-refresh-permit");
                while std::fs::remove_file(&permit).is_err() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
        true
    }

    async fn refresh_while_it_pays(
        &self,
        session: &SessionId,
        kept: &KeptPrompt,
        wait: Wait,
    ) -> Result<(), CacheRefreshError> {
        loop {
            let reads = *kept.reads();
            if !may_refresh(reads) {
                return Ok(());
            }
            let since =
                |now: i64| Duration::from_millis(u64::try_from(now - reads.last_ms).unwrap_or(0));
            self.due(kept.ttl, wait, since(self.clock.now().as_millis()))
                .await;
            // Nothing is known to be cached before the provider begins to answer.
            let known = async {
                while kept.usage.get().is_none() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            let left = lifetime(kept.ttl).saturating_sub(since(self.clock.now().as_millis()));
            if tokio::time::timeout(left, known).await.is_err() {
                return Ok(());
            }
            // A timer may stand still while the machine sleeps.
            let now = self.clock.now().as_millis();
            if since(now) >= lifetime(kept.ttl) {
                return Ok(());
            }
            let remaining = lifetime(kept.ttl).saturating_sub(since(now));
            let staged = match tokio::time::timeout(
                CALL_BOUND.min(remaining),
                self.stage(session, kept, reads),
            )
            .await
            {
                Ok(result) => result?,
                Err(elapsed) => {
                    if since(self.clock.now().as_millis()) >= lifetime(kept.ttl) {
                        return Err(CacheRefreshError::Deadline(elapsed));
                    }
                    // A busy provider slot may free before the prompt expires.
                    continue;
                }
            };
            let staged = match staged {
                Stage::Ready(staged) => *staged,
                Stage::Stop => return Ok(()),
                Stage::BudgetBusy(ceiling) => {
                    let Some(budget) = &kept.spend else {
                        return Ok(());
                    };
                    let left =
                        lifetime(kept.ttl).saturating_sub(since(self.clock.now().as_millis()));
                    match tokio::time::timeout(left, budget.wait_optional_room(ceiling)).await {
                        Ok(true) => {
                            // Give a finishing turn a moment to park or advance
                            // before retrying on the same prompt.
                            tokio::time::sleep(Duration::from_millis(200).min(left)).await;
                            continue;
                        }
                        Ok(false) | Err(_) => return Ok(()),
                    }
                }
            };
            // Counted at its ceiling until its bill is known.
            let most = match staged.started.ceiling {
                Some(ceiling) => reads.spent.checked_add(ceiling)?,
                None => reads.spent,
            };
            *kept.reads() = Reads {
                last_ms: now,
                count: reads.count + 1,
                spent: most,
                over: false,
            };
            let outcome = self.read_again(session, staged).await?;
            kept.reads().spent = reads.spent.checked_add(outcome.billed)?;
            if outcome.missed {
                return Ok(());
            }
        }
    }

    /// Hold a place on the transport, among the subagents' for one of theirs.
    async fn refresh_capacity(
        &self,
        opener: &grapt_provider::AttemptOpener,
        record: &grapt_session::SessionRecord,
    ) -> Result<grapt_provider::AttemptCapacity, CacheRefreshError> {
        Ok(match self.location.child_limit(record)? {
            Some(limit) => {
                opener
                    .reserve_child_capacity_observed(limit, |_, _| {})
                    .await?
            }
            None => opener.reserve_capacity().await?,
        })
    }

    /// Stage one read when it still pays after `reads`, fits the allowance and
    /// is the cached request byte for byte. Nothing is sent.
    async fn stage(
        &self,
        session: &SessionId,
        kept: &KeptPrompt,
        reads: Reads,
    ) -> Result<Stage, CacheRefreshError> {
        // A thinking budget is part of the cached prompt and must stay below
        // `max_tokens`, so no small request reads what such a request wrote.
        let Some(mut request) = kept
            .request()
            .filter(|request| !matches!(request.thinking, Some(ThinkingConfig::Enabled { .. })))
        else {
            return Ok(Stage::Stop);
        };
        let Some(usage) = kept.usage.get() else {
            return Ok(Stage::Stop);
        };
        let checked = self.location.preflight(session)?;
        let target = checked.issued;
        // Another model or lifetime was chosen since: the next turn will not
        // read this prompt.
        if request.model != *target.model_ref() || checked.conversation_cache != kept.ttl {
            return Ok(Stage::Stop);
        }
        let (provider, model) = (target.provider().clone(), target.model().clone());
        let Some(opener) = checked.providers.openers.get(&provider) else {
            return Ok(Stage::Stop);
        };
        let service_tier = opener
            .service_tier()
            .map(grapt_provider::ServiceTier::as_str);
        let Some(pricing) = select_refresh_pricing(
            session,
            &checked.providers,
            (&provider, &model),
            service_tier,
            kept.spend.is_some(),
        ) else {
            return Ok(Stage::Stop);
        };
        // Not even if all of it were the conversation's: no place is taken.
        if matches!(
            evaluate_payoff(
                session,
                &pricing,
                (&provider, &model),
                usage,
                kept.ttl,
                (1, 1),
                reads,
            )?,
            Payoff::Stop
        ) {
            return Ok(Stage::Stop);
        }
        request.model = target.model_ref().clone();
        request.max_tokens = MaxOutputTokens::new(1).ok_or(CacheRefreshError::Identity)?;
        let authority = crate::production::request_authority(
            &request.tools,
            request.web_search.is_some(),
            target,
        )?;
        let attempt = PhysicalAttemptId::new(format!("pat_{}", self.ids.mint().as_str()))
            .ok_or(CacheRefreshError::Identity)?;
        let opened = opener.open_usage_only_reserved_for_session(
            attempt.clone(),
            authority,
            ProviderRequest::AnthropicMessages(request),
            self.refresh_capacity(opener, &checked.record).await?,
            Some(session),
        )?;
        let same = opened
            .cache_fingerprint()
            .is_some_and(|staged| same_prompt(&staged, &kept.fingerprint));
        let Some(conversation) = opened.conversation_share().filter(|_| same) else {
            return Err(CacheRefreshError::Changed);
        };
        let (ceiling, spend) = match reserve_payoff(
            session,
            &pricing,
            (&provider, &model),
            usage,
            kept,
            conversation,
            reads,
        )? {
            ReservedPayoff::Ready { ceiling, spend } => (ceiling, spend),
            ReservedPayoff::Stop => return Ok(Stage::Stop),
            ReservedPayoff::BudgetBusy(ceiling) => return Ok(Stage::BudgetBusy(ceiling)),
        };
        let agent = checked.record.agent.unwrap_or_else(|| "default".to_owned());
        let started = RefreshStarted {
            attempt: attempt.clone(),
            agent: AgentId::new(agent).ok_or(CacheRefreshError::Identity)?,
            provider,
            model,
            ceiling,
        };
        let price = match pricing {
            RefreshPricing::Priced(price) => Some(price),
            RefreshPricing::UnpricedAnthropic => None,
        };
        Ok(Stage::Ready(Box::new(Staged {
            attempt,
            reader: opened.into_parts().1,
            price,
            started,
            spend,
        })))
    }

    /// Send a staged read and account for it, returning what it billed and
    /// whether it missed the cache.
    async fn read_again(
        &self,
        session: &SessionId,
        staged: Staged,
    ) -> Result<ReadOutcome, CacheRefreshError> {
        let Staged {
            attempt,
            reader,
            price,
            started,
            mut spend,
        } = staged;
        // Recorded first, so a call that was sent is never missing.
        let data = cache_refresh::encode_started(&started);
        self.record_refresh(session, cache_refresh::STARTED_KIND, data)
            .await?;
        if let Some(spend) = &mut spend {
            spend.sent();
        }
        let answer = tokio::time::timeout(CALL_BOUND, grapt_runtime::read_refresh(reader)).await?;
        let (cost, usage, refused) = match answer {
            RefreshAnswer::Billed(usage) => {
                let billed = grapt_runtime::price_usage(&usage)
                    .ok_or_else(|| CacheRefreshError::Unknown("its usage is incomplete".into()))?;
                let cost = match price {
                    Some(price) => price.estimate(billed)?,
                    None => MoneyUsd::ZERO,
                };
                (cost, Some(usage), None)
            }
            RefreshAnswer::Refused(reason) => (MoneyUsd::ZERO, None, Some(reason)),
            RefreshAnswer::Unknown(reason) => return Err(CacheRefreshError::Unknown(reason)),
        };
        if let Some(spend) = spend {
            spend.settle(cost);
        }
        let missed = usage.as_deref().is_some_and(cache_missed);
        let ended = RefreshEnded {
            usage: usage.map(|usage| UsageObservedFact::new(attempt.clone(), terminal(&usage))),
            attempt,
        };
        let data = cache_refresh::encode_ended(&ended);
        self.record_refresh(session, cache_refresh::ENDED_KIND, data)
            .await?;
        refused.map_or(
            Ok(ReadOutcome {
                billed: cost,
                missed,
            }),
            |reason| Err(CacheRefreshError::Refused(reason)),
        )
    }

    async fn record_refresh(
        &self,
        session: &SessionId,
        kind_name: &'static str,
        data: serde_json::Value,
    ) -> Result<(), CacheRefreshError> {
        let id: EventId = format!("evt_{}", self.ids.mint().as_str())
            .parse()
            .map_err(|_| CacheRefreshError::Identity)?;
        let version = grapt_types::EventVersion::new(1).ok_or(CacheRefreshError::Identity)?;
        let created_ms = self.clock.now().as_millis();
        let aggregate = grapt_store::AggregateId::Session(session.clone());
        self.location
            .access
            .gateway()
            .exclusive(move |inbox| -> Result<(), grapt_store::WriteError> {
                let writer = inbox.store().fencing_token(&aggregate)?;
                let (_, notices) = inbox.store_mut().append(
                    grapt_store::AppendInput {
                        id: &id,
                        aggregate,
                        writer,
                        kind_name,
                        version,
                        created_ms,
                        data: &data,
                    },
                    &mut [],
                )?;
                notices.discard();
                Ok(())
            })
            .await
            .map_err(InboxAccessError::Gateway)
            .and_then(|appended| appended.map_err(InboxAccessError::Operation))
            .map_err(CacheRefreshError::Record)
    }
}

/// Decide how to price a refresh candidate, logging once when it must be skipped.
fn select_refresh_pricing(
    session: &SessionId,
    providers: &crate::providers::generation::LiveProviders,
    (provider, model): (&ProviderId, &grapt_types::ModelId),
    service_tier: Option<&str>,
    budget_active: bool,
) -> Option<RefreshPricing> {
    match resolve_refresh_price(providers, provider, model, service_tier) {
        Ok(price) => Some(RefreshPricing::Priced(price)),
        Err(CatalogPriceError::Missing) => {
            if budget_active {
                grapt_extensions::server_log::warn(format_args!(
                    "session {session}: skipping cache refresh for {provider}/{model}: model has no catalog price while USD budget is active"
                ));
                return None;
            }
            if supports_unpriced_cache_refresh(provider.as_str()) {
                Some(RefreshPricing::UnpricedAnthropic)
            } else {
                grapt_extensions::server_log::warn(format_args!(
                    "session {session}: skipping cache refresh for {provider}/{model}: model has no catalog price"
                ));
                None
            }
        }
        Err(other) => {
            grapt_extensions::server_log::warn(format_args!(
                "session {session}: skipping cache refresh for {provider}/{model}: {other}"
            ));
            None
        }
    }
}

enum ReservedPayoff {
    Ready {
        ceiling: Option<MoneyUsd>,
        spend: Option<OptionalSpend>,
    },
    Stop,
    BudgetBusy(MoneyUsd),
}

fn reserve_payoff(
    session: &SessionId,
    pricing: &RefreshPricing,
    (provider, model): (&ProviderId, &grapt_types::ModelId),
    usage: &TokenUsage,
    kept: &KeptPrompt,
    conversation: (u64, u64),
    reads: Reads,
) -> Result<ReservedPayoff, CacheRefreshError> {
    match evaluate_payoff(
        session,
        pricing,
        (provider, model),
        usage,
        kept.ttl,
        conversation,
        reads,
    )? {
        Payoff::Stop => Ok(ReservedPayoff::Stop),
        Payoff::Priced(ceiling) => {
            let spend = match &kept.spend {
                Some(budget) => match budget.reserve_optional(ceiling) {
                    Some(spend) => Some(spend),
                    None => return Ok(ReservedPayoff::BudgetBusy(ceiling)),
                },
                None => None,
            };
            Ok(ReservedPayoff::Ready {
                ceiling: Some(ceiling),
                spend,
            })
        }
        Payoff::Unpriced => {
            if reads.count == 0 {
                grapt_extensions::server_log::info(format_args!(
                    "session {session}: model {provider}/{model} has no catalog price; refreshing cached prompt with cautious Anthropic cache ratios (up to {MAX_UNPRICED_REFRESHES} reads)"
                ));
            }
            Ok(ReservedPayoff::Ready {
                ceiling: None,
                spend: None,
            })
        }
    }
}

/// Evaluate whether another refresh read pays for `conversation` share of `usage`.
fn evaluate_payoff(
    session: &SessionId,
    pricing: &RefreshPricing,
    (provider, model): (&ProviderId, &grapt_types::ModelId),
    usage: &TokenUsage,
    ttl: PromptCacheTtl,
    conversation: (u64, u64),
    reads: Reads,
) -> Result<Payoff, CacheRefreshError> {
    let prompt = cached_prompt(usage, ttl, conversation);
    match pricing {
        RefreshPricing::Priced(price) => match price.cache_refresh_plan(prompt, ttl)? {
            CacheRefreshPlan::Pays(refresh) if refresh.pays_after(reads.spent) => {
                Ok(Payoff::Priced(refresh.ceiling()))
            }
            CacheRefreshPlan::MissingCacheRates => {
                grapt_extensions::server_log::warn(format_args!(
                    "session {session}: skipping cache refresh for {provider}/{model}: catalog price omits cache rates"
                ));
                Ok(Payoff::Stop)
            }
            CacheRefreshPlan::Pays(_) | CacheRefreshPlan::DoesNotPay => Ok(Payoff::Stop),
        },
        RefreshPricing::UnpricedAnthropic => {
            if anthropic_fallback_cache_refresh(
                provider.as_str(),
                prompt,
                ttl,
                reads.count,
                MAX_UNPRICED_REFRESHES,
            ) {
                Ok(Payoff::Unpriced)
            } else {
                Ok(Payoff::Stop)
            }
        }
    }
}

/// Look up a model's catalog price from the bundled snapshot, refreshed profile
/// cache, or admitted inventory metadata.
fn resolve_refresh_price(
    providers: &crate::providers::generation::LiveProviders,
    provider: &ProviderId,
    model: &grapt_types::ModelId,
    service_tier: Option<&str>,
) -> Result<CatalogPrice, CatalogPriceError> {
    match CatalogPrice::lookup(
        providers.cached_catalog.as_deref(),
        provider.as_str(),
        model.as_str(),
        service_tier,
    ) {
        Ok(price) => Ok(price),
        Err(CatalogPriceError::Missing) => {
            let inventory = providers.targets.0.inventory();
            let record = inventory.as_deref().and_then(|inv| {
                inv.available()
                    .iter()
                    .find(|row| row.provider() == provider && row.id() == model)
            });
            match record {
                Some(row) => {
                    CatalogPrice::from_model_record(provider.as_str(), row.metadata(), service_tier)
                }
                None => Err(CatalogPriceError::Missing),
            }
        }
        Err(other) => Err(other),
    }
}

/// Whether both requests cover the same cached prompt. `tools` and
/// `instructions` compare raw wire bytes (including Layer 0 `cache_control`
/// markers), while `input` normalizes rolling conversation `cache_control`
/// markers; conversation cache TTL is checked separately against `kept.ttl`
/// before staging, and only `max_tokens` differs in options.
fn same_prompt(staged: &RequestCacheFingerprint, cached: &RequestCacheFingerprint) -> bool {
    let (staged, cached) = (staged.components(), cached.components());
    staged.target == cached.target
        && staged.routing == cached.routing
        && staged.tools == cached.tools
        && staged.instructions == cached.instructions
        && staged.input == cached.input
}

fn token_count(field: &grapt_types::usage::UsageField) -> u64 {
    field.count().map_or(0, |count| count.value())
}

/// Whether a read did not find its prompt in the cache: it wrote new cache
/// tokens or read none from the cache.
fn cache_missed(usage: &TokenUsage) -> bool {
    token_count(usage.cache_write()) > 0 || token_count(usage.cache_read()) == 0
}

/// What the reported usage says is cached. A prompt below the provider's
/// minimum was neither read nor written, so nothing of it is.
fn cached_prompt(
    usage: &TokenUsage,
    ttl: PromptCacheTtl,
    (conversation, body): (u64, u64),
) -> CachedPrompt {
    let cached = token_count(usage.cache_read()).saturating_add(token_count(usage.cache_write()));
    let expiring = match ttl {
        PromptCacheTtl::OneHour => cached,
        // Tools and instructions are always cached for an hour, so only the
        // conversation's share of the tokens is written again.
        PromptCacheTtl::FiveMinutes => {
            let share = u128::from(cached) * u128::from(conversation) / u128::from(body.max(1));
            u64::try_from(share).unwrap_or(cached)
        }
    };
    CachedPrompt {
        input: token_count(usage.input_total()).max(cached),
        cached,
        expiring,
    }
}

fn terminal(usage: &TokenUsage) -> grapt_types::AttemptUsage {
    grapt_types::AttemptUsage::observed(
        usage.input_total().clone(),
        usage.input_fresh().clone(),
        usage.output().clone(),
        usage.reasoning().clone(),
        usage.cache_read().clone(),
        usage.cache_write().clone(),
        usage.total().clone(),
        UsageObservationPhase::Terminal,
    )
    .with_cache_write_breakdown(
        usage.cache_write_5m().clone(),
        usage.cache_write_1h().clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read that waits its whole bound for a place, and as long again to be
    /// sent, still begins before the entry expires.
    #[test]
    fn every_read_begins_before_the_lifetime_it_was_pinned_to_ends() {
        for ttl in [PromptCacheTtl::FiveMinutes, PromptCacheTtl::OneHour] {
            assert!(refresh_after(ttl) + CALL_BOUND < lifetime(ttl), "{ttl:?}");
        }
    }

    #[test]
    fn hard_cap_stops_at_max_refreshes_even_when_catalog_still_pays(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let price = CatalogPrice::bundled("anthropic", "claude-fable-5-1", None)?;
        let prompt = CachedPrompt {
            input: 100_000,
            cached: 100_000,
            expiring: 100_000,
        };
        let refresh = price
            .cache_refresh(prompt, PromptCacheTtl::OneHour)?
            .ok_or("expected paying refresh")?;
        let mut reads = Reads {
            last_ms: 0,
            count: 0,
            spent: MoneyUsd::ZERO,
            over: false,
        };
        while may_refresh(reads) && refresh.pays_after(reads.spent) {
            reads.count += 1;
            reads.spent = reads.spent.checked_add(MoneyUsd::new(0.025)?)?;
        }
        assert_eq!(reads.count, MAX_REFRESHES);
        assert!(
            refresh.pays_after(reads.spent),
            "catalog still pays past 24"
        );
        assert!(!may_refresh(reads));
        Ok(())
    }

    #[test]
    fn cache_missed_flags_any_write_or_zero_read() -> Result<(), Box<dyn std::error::Error>> {
        let usage = |read, write| -> Result<TokenUsage, grapt_types::TokenCountError> {
            let field = |n| grapt_types::TokenCount::new(n).map(grapt_types::UsageField::reported);
            Ok(TokenUsage::new(
                field(read + write)?,
                field(0)?,
                field(1)?,
                grapt_types::UsageField::ABSENT,
                field(read)?,
                field(write)?,
                grapt_types::UsageField::ABSENT,
            ))
        };
        assert!(!cache_missed(&usage(100_000, 0)?));
        assert!(cache_missed(&usage(0, 100_000)?));
        assert!(cache_missed(&usage(50_000, 50_000)?));
        assert!(cache_missed(&usage(0, 0)?));
        Ok(())
    }
}
