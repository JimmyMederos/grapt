//! The USD limit an interrupted turn carries into its automatic resume: the
//! limit its prompt set, less what the turn has durably billed since. A spend
//! that cannot be read never resumes the turn without its limit.

use std::collections::BTreeMap;

use grapt_session::history::accounting::AccountingAttempt;
use grapt_store::EventStore;
use grapt_types::service_tier::ServiceTier;
use grapt_types::{MoneyUsd, ProviderId, SessionId, UsdLimit};

use crate::application::{attempt_cost, pooled_accounting, ServerApplication};

/// Why an interrupted turn is not resumed under its USD limit.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum BudgetRefusal {
    /// The turn already billed its whole limit.
    Spent { limit: UsdLimit, spent: MoneyUsd },
    /// What the turn billed, or what it may bill, could not be read; the
    /// cause names the record that was missing or unreadable.
    Unverifiable(&'static str),
    /// The turn's calls go out under a service tier billed above the catalog
    /// rates, which a past call cannot be priced at.
    PremiumTier(ServiceTier),
}

impl BudgetRefusal {
    /// The durable reason recorded on the resume row.
    pub(super) fn reason(&self) -> &'static str {
        match self {
            Self::Spent { .. } => "usd_budget_spent",
            Self::Unverifiable(_) | Self::PremiumTier(_) => "usd_budget_unverifiable",
        }
    }

    /// What the session status tells the user, with the way on.
    pub(super) fn notice(&self) -> String {
        match self {
            Self::Spent { limit, spent } => format!(
                "Automatic resume did not start: this turn already spent ${:.4} of its ${:.4} budget; work so far is kept. Send a follow-up prompt with a new budget to continue.",
                spent.amount(),
                limit.amount().amount()
            ),
            Self::PremiumTier(tier) => format!(
                "Automatic resume did not start: this turn's calls run under the `{}` service tier, whose spend cannot be priced against its USD budget; work so far is kept. Send a follow-up prompt to continue, or set a `default` service tier to resume budgeted turns.",
                tier.as_str()
            ),
            Self::Unverifiable(_) => "Automatic resume did not start: this turn's spend against its USD budget could not be read, and it is never resumed without its limit; work so far is kept. Send a follow-up prompt to continue.".to_owned(),
        }
    }
}

/// The limit the resume carries: `None` when the turn set none.
pub(super) fn carried(
    application: &ServerApplication,
    store: &EventStore,
    session: &SessionId,
    origin_seq: u64,
) -> Result<Option<UsdLimit>, BudgetRefusal> {
    let Some(origin) = origin(store, session, origin_seq)? else {
        return Ok(None);
    };
    let mut sessions = vec![session.clone()];
    sessions.extend(descendants(store, session)?);
    let spent = spent_since(application, &sessions, &origin)?;
    UsdLimit::new(origin.limit.amount().amount() - spent.amount())
        .filter(|remaining| remaining.amount() > MoneyUsd::ZERO)
        .map(Some)
        .ok_or(BudgetRefusal::Spent {
            limit: origin.limit,
            spent,
        })
}

/// The inputs of the last run of `?1` that carry limits, newest first: a
/// message steered into a limited turn leaves that turn's limits standing.
const LAST_RUN_LIMITS: &str = "SELECT id, metadata_json FROM session_message
     WHERE session_id = ?1 AND type IN ('user', 'synthetic') AND metadata_json IS NOT NULL
       AND seq > (SELECT COALESCE(MAX(ended.seq), 0) FROM event ended
             WHERE ended.aggregate_family = 'session' AND ended.aggregate_id = ?1
               AND ended.type IN ('session.execution.succeeded.1',
                   'session.execution.failed.1', 'session.execution.interrupted.1')
               AND ended.seq < (SELECT COALESCE(MAX(started.seq), 0) FROM event started
                     WHERE started.aggregate_family = 'session' AND started.aggregate_id = ?1
                       AND started.type = 'session.execution.started.1'))
     ORDER BY seq DESC";

/// Write into `metadata`, for the turn that continues the last run of
/// `session`, the limits that run had: its step cap again, and what is left of
/// its USD limit.
pub(super) fn carry_last_run(
    application: &ServerApplication,
    inbox: &grapt_session::inbox::LentInbox<'_>,
    session: &SessionId,
    metadata: &mut serde_json::Value,
) -> Result<(), BudgetRefusal> {
    let unreadable = |_| BudgetRefusal::Unverifiable("last run's inputs");
    let mut query = inbox
        .store()
        .connection()
        .prepare(LAST_RUN_LIMITS)
        .map_err(unreadable)?;
    let inputs = query
        .query_map([session.as_str()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(unreadable)?;
    for (input, set) in inputs {
        let set: serde_json::Value = serde_json::from_str(&set)
            .map_err(|_| BudgetRefusal::Unverifiable("last run's input metadata"))?;
        if let (None, Some(steps)) = (metadata.get("maxSteps"), set.get("maxSteps")) {
            metadata["maxSteps"] = steps.clone();
        }
        if metadata.get("maxBudgetUsd").is_some() || set.get("maxBudgetUsd").is_none() {
            continue;
        }
        let origin = input
            .parse()
            .ok()
            .and_then(|input| inbox.admission_coordinates_in(session, &input).ok())
            .ok_or(BudgetRefusal::Unverifiable("last run's input admission"))?;
        if let Some(left) = carried(application, inbox.store(), session, origin.seq)? {
            metadata["maxBudgetUsd"] = serde_json::json!(left.amount().amount());
        }
    }
    Ok(())
}

/// The turn's prompt: the limit it set and where it was admitted.
struct Origin {
    limit: UsdLimit,
    seq: u64,
    created_ms: i64,
}

/// The `maxBudgetUsd` the turn's own prompt was admitted with.
fn origin(
    store: &EventStore,
    session: &SessionId,
    origin_seq: u64,
) -> Result<Option<Origin>, BudgetRefusal> {
    let seq = i64::try_from(origin_seq).map_err(|_| BudgetRefusal::Unverifiable("origin seq"))?;
    let (metadata, created_ms): (Option<String>, i64) = store
        .connection()
        .query_row(
            "SELECT CASE WHEN json_valid(data) THEN json_extract(data, '$.input.data.metadata') END,
                    created
             FROM event
             WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND seq = ?2
               AND type = 'session.input.admitted.1'",
            rusqlite::params![session.as_str(), seq],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| BudgetRefusal::Unverifiable("origin prompt"))?;
    let metadata = metadata
        .map(|raw| serde_json::from_str::<serde_json::Value>(&raw))
        .transpose()
        .map_err(|_| BudgetRefusal::Unverifiable("origin metadata"))?;
    let limit = grapt_session::inbox::admission::options::max_budget_usd(metadata.as_ref())
        .map_err(|_| BudgetRefusal::Unverifiable("origin budget"))?;
    Ok(limit.map(|limit| Origin {
        limit,
        seq: origin_seq,
        created_ms,
    }))
}

/// The most subagent Sessions one turn's spend is read across; a larger tree
/// leaves the spend unknown rather than unbounded work on the writer.
const MAX_DESCENDANTS: usize = 128;

/// Every subagent Session below `session`, at any depth: their calls bill
/// against the limit of the turn that delegated to them.
fn descendants(store: &EventStore, session: &SessionId) -> Result<Vec<SessionId>, BudgetRefusal> {
    let unreadable = |_| BudgetRefusal::Unverifiable("subagent sessions");
    let connection = store.connection();
    let installed: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master
                           WHERE type = 'table' AND name = 'subagent_operation')",
            [],
            |row| row.get(0),
        )
        .map_err(unreadable)?;
    if !installed {
        // No subagent ever ran in this store.
        return Ok(Vec::new());
    }
    let mut children = connection
        .prepare(
            "SELECT DISTINCT child_session_id FROM subagent_operation
             WHERE parent_session_id = ?1 ORDER BY child_session_id",
        )
        .map_err(unreadable)?;
    let mut found: Vec<SessionId> = Vec::new();
    let mut next = 0;
    let mut parent = session.clone();
    loop {
        let rows = children
            .query_map([parent.as_str()], |row| row.get::<_, String>(0))
            .map_err(unreadable)?;
        for raw in rows {
            let child: SessionId = raw
                .map_err(unreadable)?
                .parse()
                .map_err(|_| BudgetRefusal::Unverifiable("subagent session id"))?;
            if &child == session || found.contains(&child) {
                continue;
            }
            if found.len() >= MAX_DESCENDANTS {
                return Err(BudgetRefusal::Unverifiable("subagent session count"));
            }
            found.push(child);
        }
        let Some(child) = found.get(next) else {
            return Ok(found);
        };
        parent = child.clone();
        next += 1;
    }
}

/// Every attempt the turn and its subagents sent after its prompt, at catalog
/// API rates. One the provider refused before its model ran billed nothing.
/// Any other attempt sent without a priced, final usage, or under a tier
/// that bills above those rates, makes the whole spend unknown.
fn spent_since(
    application: &ServerApplication,
    sessions: &[SessionId],
    origin: &Origin,
) -> Result<MoneyUsd, BudgetRefusal> {
    let snapshots = pooled_accounting(application, sessions).map_err(|error| {
        grapt_extensions::server_log::warn(format_args!(
            "session {}: turn spend unreadable detail={error}",
            sessions.first().map_or("", SessionId::as_str)
        ));
        BudgetRefusal::Unverifiable("attempt accounting")
    })?;
    let tiers = application.catalog_snapshot().service_tiers.clone();
    let mut spent = MoneyUsd::ZERO;
    for (index, snapshot) in snapshots.iter().enumerate() {
        if !snapshot.enumeration_complete {
            return Err(BudgetRefusal::Unverifiable("attempt enumeration"));
        }
        if !snapshot.operational_coverage_complete {
            return Err(BudgetRefusal::Unverifiable("attempt coverage"));
        }
        for attempt in &snapshot.attempts {
            // An attempt that opened no message, a retry or a failed call, is
            // placed by its own admission.
            let opened = attempt.opening.as_ref().map(|at| (at.seq, at.created_ms));
            let admitted = attempt.request_cache.as_ref();
            let placed = opened.or(admitted.map(|at| (at.seq, at.admitted_ms)));
            // The turn's own attempts are ordered by seq; a subagent's Session
            // has its own seq, so only its commit time places it in the turn.
            let before = placed.is_some_and(|(seq, created_ms)| {
                if index == 0 {
                    seq <= origin.seq
                } else {
                    created_ms < origin.created_ms
                }
            });
            if !attempt.send_permitted || attempt.unbilled || before {
                continue;
            }
            spent = spent
                .checked_add(standard_cost(application, &tiers, attempt)?)
                .map_err(|_| BudgetRefusal::Unverifiable("spend total"))?;
        }
    }
    Ok(spent)
}

/// One attempt at catalog API rates, once its provider's tier allows them.
fn standard_cost(
    application: &ServerApplication,
    tiers: &BTreeMap<ProviderId, ServiceTier>,
    attempt: &AccountingAttempt,
) -> Result<MoneyUsd, BudgetRefusal> {
    let provider = attempt
        .selection
        .as_ref()
        .map(|selection| selection.provider());
    standard_tier(tiers, provider)?;
    attempt_cost(application, attempt)
        .map_err(|_| BudgetRefusal::Unverifiable("attempt price"))?
        .ok_or(BudgetRefusal::Unverifiable(
            "attempt without a priced final usage",
        ))
}

/// Which tier a past attempt was sent under is not recorded, so an attempt
/// to a provider whose requests carry a tier billed above the catalog rates
/// (`priority`, or `auto`, which may run as priority) cannot be priced.
fn standard_tier(
    tiers: &BTreeMap<ProviderId, ServiceTier>,
    provider: Option<&ProviderId>,
) -> Result<(), BudgetRefusal> {
    match provider.and_then(|provider| tiers.get(provider)) {
        Some(&tier @ (ServiceTier::Priority | ServiceTier::Auto)) => {
            Err(BudgetRefusal::PremiumTier(tier))
        }
        Some(ServiceTier::Default | ServiceTier::Flex) | None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A resumed turn's past attempts at a premium tier are never priced at
    /// standard rates; only the provider that sends the tier is refused.
    #[test]
    fn only_a_premium_tier_provider_refuses_standard_pricing() -> Result<(), String> {
        let openai = ProviderId::new("openai").ok_or("provider")?;
        let other = ProviderId::new("other").ok_or("provider")?;
        for tier in [ServiceTier::Priority, ServiceTier::Auto] {
            let tiers = BTreeMap::from([(openai.clone(), tier)]);
            assert_eq!(
                standard_tier(&tiers, Some(&openai)),
                Err(BudgetRefusal::PremiumTier(tier))
            );
            assert_eq!(standard_tier(&tiers, Some(&other)), Ok(()));
            assert_eq!(standard_tier(&tiers, None), Ok(()));
        }
        for tier in [ServiceTier::Default, ServiceTier::Flex] {
            let tiers = BTreeMap::from([(openai.clone(), tier)]);
            assert_eq!(standard_tier(&tiers, Some(&openai)), Ok(()));
        }
        let notice = BudgetRefusal::PremiumTier(ServiceTier::Auto).notice();
        assert!(
            notice.contains("`auto`") && notice.contains("follow-up"),
            "{notice}"
        );
        Ok(())
    }
}
