//! The USD limit an interrupted turn carries into its automatic resume: the
//! limit its prompt set, less what the turn has durably billed since. A spend
//! that cannot be read never resumes the turn without its limit. A turn a
//! helper's result starts continues its parent's last run the same way.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use grapt_session::history::accounting::{AccountingAttempt, AccountingOperation};
use grapt_session::inbox::admission::options;
use grapt_session::inbox::is_question_input;
use grapt_store::EventStore;
use grapt_types::service_tier::ServiceTier;
use grapt_types::{MoneyUsd, ProviderId, SessionId, UsdLimit};
use rusqlite::{types::Type, Connection, OptionalExtension as _};

use crate::application::{attempt_cost, pooled_accounting, ServerApplication};

/// Why an interrupted turn is not resumed under its USD limit.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum BudgetRefusal {
    /// The turn already billed its whole limit.
    Spent { limit: UsdLimit, spent: MoneyUsd },
    /// What the turn billed, or what it may bill, could not be read; the
    /// cause names the record that was missing or unreadable.
    Unverifiable(&'static str),
    /// A subagent that still runs has a call out, so its bill is not known yet.
    InFlight,
    /// The turn's calls go out under a service tier billed above the catalog
    /// rates, which a past call cannot be priced at.
    PremiumTier(ServiceTier),
}

impl BudgetRefusal {
    /// The durable reason recorded on the resume row.
    pub(super) fn reason(&self) -> &'static str {
        match self {
            Self::Spent { .. } => "usd_budget_spent",
            Self::Unverifiable(_) | Self::InFlight | Self::PremiumTier(_) => {
                "usd_budget_unverifiable"
            }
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
            Self::Unverifiable(_) | Self::InFlight => "Automatic resume did not start: this turn's spend against its USD budget could not be read, and it is never resumed without its limit; work so far is kept. Send a follow-up prompt to continue.".to_owned(),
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

/// The `kind` of the input that wakes a parent for a helper's result.
pub(super) const AGENT_RESULT: &str = "agent_result";

/// The `kind` of the input that wakes a Session for a background command.
pub(super) const SHELL_RESULT: &str = "shell_result";
/// The `kind` of the input that wakes a Session for its user's answer.
pub(super) const QUESTION_RESULT: &str = "question_result";
/// The `kind`s of the records a command and an answer leave. They are mail:
/// they open no turn and set no limits, whichever turn reads them.
pub(super) use grapt_session::inbox::{QUESTION_RECORD, SHELL_RECORD};

/// The most turns helper and command results may start in a row. A turn that
/// starts either and ends is woken by it, so without a prompt in between
/// nothing else ends that cycle when the user set no limit.
const MAX_WAKES: usize = 64;

/// Why a helper's result starts no turn that continues the last run.
#[derive(Debug, thiserror::Error)]
pub(super) enum ContinuationRefusal {
    #[error("the parent's USD limit refuses another turn: {}", .0.reason())]
    Budget(BudgetRefusal),
    #[error("{0}")]
    Allowance(#[from] grapt_runtime::UsdBudgetError),
    #[error("the parent's step limit is used up")]
    Steps,
    #[error("background results already started {MAX_WAKES} turns since the last prompt")]
    Wakes,
}

impl From<BudgetRefusal> for ContinuationRefusal {
    fn from(refusal: BudgetRefusal) -> Self {
        Self::Budget(refusal)
    }
}

impl ContinuationRefusal {
    pub(super) fn passes(&self) -> bool {
        matches!(self, Self::Budget(BudgetRefusal::InFlight))
    }
}

/// One input of the work a wake continues.
struct Input {
    id: String,
    seq: i64,
    metadata: serde_json::Value,
    /// A user's queued prompt: it is taken only once no turn is owed, so it
    /// opens its own even within a run another input started.
    queued: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct InputLimits {
    steps: Option<NonZeroU32>,
    usd: Option<UsdLimit>,
    background_timeout: Option<grapt_types::BackgroundTimeout>,
}

fn kind_of(metadata: &serde_json::Value) -> Option<&str> {
    metadata.get("kind")?.as_str()
}

impl Input {
    /// Whether the service started this turn to go on with the one before it.
    /// Its limits only restate that turn's.
    fn continues(&self) -> bool {
        self.wakes() || matches!(self.kind(), Some("auto_resume" | QUESTION_RESULT))
    }

    /// Whether a background result started this turn.
    fn wakes(&self) -> bool {
        matches!(self.kind(), Some(AGENT_RESULT | SHELL_RESULT))
    }

    /// What started this input. The kinds of a question's inputs count only
    /// under the identities reserved for them: anyone may write metadata.
    fn kind(&self) -> Option<&str> {
        kind_of(&self.metadata).filter(|kind| {
            !matches!(*kind, QUESTION_RECORD | QUESTION_RESULT) || is_question_input(&self.id)
        })
    }

    /// The limits this input was sent with; a JSON `null` sets none.
    fn limits(&self) -> Result<InputLimits, BudgetRefusal> {
        let set = |name| self.metadata.get(name).filter(|value| !value.is_null());
        let steps = set("maxSteps").map(|_| options::max_steps(Some(&self.metadata)));
        let steps = steps
            .transpose()
            .map_err(|_| BudgetRefusal::Unverifiable("last run's step limit"))?;
        let usd = options::parse_usd_limit(set("maxBudgetUsd"))
            .map_err(|_| BudgetRefusal::Unverifiable("last run's budget"))?;
        let bg = set("backgroundTimeoutMs")
            .map(|_| options::background_timeout(Some(&self.metadata)))
            .transpose()
            .map_err(|_| BudgetRefusal::Unverifiable("last run's background timeout"))?;
        Ok(InputLimits {
            steps: steps.flatten(),
            usd,
            background_timeout: bg.flatten(),
        })
    }
}

/// Every input of the last run of `session` and of the runs it continued,
/// newest first, back to the turn a prompt opened. A message steered into a
/// limited turn leaves that turn's limits standing, so all of them count.
fn continued(connection: &Connection, session: &SessionId) -> rusqlite::Result<Vec<Input>> {
    let mut previous_end = connection.prepare(
        "SELECT seq FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
           AND type IN ('session.execution.succeeded.1', 'session.execution.failed.1',
               'session.execution.interrupted.1') AND seq < ?2
         ORDER BY seq DESC LIMIT 1",
    )?;
    let mut inputs = connection.prepare(
        "SELECT id, seq, COALESCE(metadata_json, 'null'), type = 'user' AND delivery = 'queue'
         FROM session_message
         WHERE session_id = ?1 AND type IN ('user', 'synthetic') ORDER BY seq DESC",
    )?;
    let mut inputs = inputs.query([session.as_str()])?;
    let mut found: Vec<Input> = Vec::new();
    let mut run_after = i64::MAX;
    while let Some(row) = inputs.next()? {
        let seq = row.get(1)?;
        let metadata = serde_json::from_str(row.get_ref(2)?.as_str()?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(2, Type::Text, Box::new(error))
        })?;
        let input = Input {
            id: row.get(0)?,
            seq,
            metadata,
            queued: row.get(3)?,
        };
        if matches!(input.kind(), Some(SHELL_RECORD | QUESTION_RECORD)) {
            continue;
        }
        if seq < run_after {
            if found.last().is_some_and(|opened| !opened.continues()) {
                break;
            }
            run_after = previous_end
                .query_row(rusqlite::params![session.as_str(), seq], |row| row.get(0))
                .optional()?
                .unwrap_or(0);
        }
        found.push(input);
        if found.last().is_some_and(|input| input.queued) {
            break;
        }
    }
    Ok(found)
}

/// Refuse a wake of `kind` once this many followed the last prompt or answer.
/// An answer is its user's own act, so it is never one of a runaway cycle.
fn refuse_runaway(kind: Option<&str>, inputs: &[Input]) -> Result<(), ContinuationRefusal> {
    if kind == Some(QUESTION_RESULT) {
        return Ok(());
    }
    let since_prompt = inputs
        .iter()
        .take_while(|input| input.continues() && input.kind() != Some(QUESTION_RESULT));
    let wakes = since_prompt.filter(|input| input.wakes());
    if wakes.count() >= MAX_WAKES {
        return Err(ContinuationRefusal::Wakes);
    }
    Ok(())
}

/// The fewest Steps any of `limits` has left, each a cap and the Steps taken
/// under it.
fn fewest_left(
    limits: impl IntoIterator<Item = (NonZeroU32, u32)>,
) -> Result<Option<NonZeroU32>, ContinuationRefusal> {
    let left = limits
        .into_iter()
        .map(|(cap, taken)| cap.get().saturating_sub(taken))
        .min();
    left.map(|left| NonZeroU32::new(left).ok_or(ContinuationRefusal::Steps))
        .transpose()
}

/// Write into `metadata`, for the turn that continues the last run of
/// `session`, the tightest Step and USD limits that work has left, and return
/// the USD allowance to spend them from while a child still spends from it.
/// Then `maxBudgetUsd` is that allowance's whole limit, which it already
/// counts everybody's spend against; otherwise it is what is left.
pub(super) fn continue_last_run(
    application: &ServerApplication,
    inbox: &grapt_session::inbox::LentInbox<'_>,
    session: &SessionId,
    metadata: &mut serde_json::Value,
) -> Result<Option<grapt_runtime::SpendBudget>, ContinuationRefusal> {
    let unreadable = |_| BudgetRefusal::Unverifiable("last run's inputs");
    let connection = inbox.store().connection();
    let inputs = continued(connection, session).map_err(unreadable)?;
    refuse_runaway(kind_of(metadata), &inputs)?;
    let (mut steps, mut budgeted) = (Vec::new(), Vec::new());
    for input in inputs.iter().filter(|input| !input.continues()) {
        let InputLimits {
            steps: cap, usd, ..
        } = input.limits()?;
        if let Some(cap) = cap {
            let taken = steps_after(connection, session, input.seq).map_err(unreadable)?;
            steps.push((cap, taken));
        }
        if usd.is_some() {
            budgeted.push(input);
        }
    }
    if let Some(left) = fewest_left(steps)? {
        metadata["maxSteps"] = serde_json::json!(left.get());
    }
    if let Some(limit) = carried_background_timeout(&inputs)? {
        metadata["backgroundTimeoutMs"] = serde_json::json!(limit.as_ms());
    }
    if budgeted.is_empty() {
        return Ok(None);
    }
    let shared = application.executor.ended_spend_budget(session);
    let whole = shared.as_ref().map(grapt_runtime::SpendBudget::limit);
    let mut tightest = whole.transpose()?;
    if shared.is_none() {
        for input in budgeted {
            let admitted = input
                .id
                .parse()
                .ok()
                .and_then(|input| inbox.admission_coordinates_in(session, &input).ok())
                .ok_or(BudgetRefusal::Unverifiable("last run's input admission"))?;
            let left = carried(application, inbox.store(), session, admitted.seq)?;
            tightest = match (tightest, left) {
                (Some(least), Some(left)) if least < left => Some(least),
                (least, left) => left.or(least),
            };
        }
    }
    if let Some(limit) = tightest {
        metadata["maxBudgetUsd"] = serde_json::json!(limit.amount().amount());
    }
    Ok(shared)
}

/// The newest non-continuing prompt that sets a background timeout override.
fn carried_background_timeout(
    inputs: &[Input],
) -> Result<Option<grapt_types::BackgroundTimeout>, BudgetRefusal> {
    for input in inputs.iter().filter(|input| !input.continues()) {
        if let Some(limit) = input.limits()?.background_timeout {
            return Ok(Some(limit));
        }
    }
    Ok(None)
}

/// The Steps `session` has taken since `seq`.
fn steps_after(connection: &Connection, session: &SessionId, seq: i64) -> rusqlite::Result<u32> {
    connection.query_row(
        "SELECT COUNT(*) FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
           AND type IN ('session.step.ended.1', 'session.step.ended.2', 'session.step.ended.3',
               'session.step.failed.1', 'session.step.failed.2', 'session.step.failed.3')
           AND seq > ?2",
        rusqlite::params![session.as_str(), seq],
        |row| row.get(0),
    )
}

/// The turn's prompt: the limit it set and where it was admitted.
struct Origin {
    limit: UsdLimit,
    seq: u64,
    created_ms: i64,
}

fn origin_metadata(
    store: &EventStore,
    session: &SessionId,
    origin_seq: u64,
) -> Result<(Option<serde_json::Value>, i64), BudgetRefusal> {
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
    Ok((metadata, created_ms))
}

/// The `maxBudgetUsd` the turn's own prompt was admitted with.
fn origin(
    store: &EventStore,
    session: &SessionId,
    origin_seq: u64,
) -> Result<Option<Origin>, BudgetRefusal> {
    let (metadata, created_ms) = origin_metadata(store, session, origin_seq)?;
    let limit = options::max_budget_usd(metadata.as_ref())
        .map_err(|_| BudgetRefusal::Unverifiable("origin budget"))?;
    Ok(limit.map(|limit| Origin {
        limit,
        seq: origin_seq,
        created_ms,
    }))
}

/// The `backgroundTimeoutMs` the turn's own prompt was admitted with.
pub(super) fn origin_background_timeout(
    store: &EventStore,
    session: &SessionId,
    origin_seq: u64,
) -> Result<Option<grapt_types::BackgroundTimeout>, BudgetRefusal> {
    let (metadata, _) = origin_metadata(store, session, origin_seq)?;
    options::background_timeout(metadata.as_ref())
        .map_err(|_| BudgetRefusal::Unverifiable("origin background timeout"))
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
/// A cache refresh whose bill never arrived counts at its ceiling. Any other
/// attempt sent without a priced, final usage, or under a tier that bills
/// above those rates, makes the whole spend unknown.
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
            let cost = standard_cost(application, &tiers, attempt)
                .or_else(|refusal| at_most(attempt.operation, refusal));
            if cost.is_err() && !attempt.terminal_observed {
                let active = application.executor.active_executions();
                if active
                    .iter()
                    .any(|(running, _)| *running == snapshot.session)
                {
                    return Err(BudgetRefusal::InFlight);
                }
            }
            spent = spent
                .checked_add(cost?)
                .map_err(|_| BudgetRefusal::Unverifiable("spend total"))?;
        }
    }
    Ok(spent)
}

/// The most an attempt without a priced bill can have cost, when that is known.
fn at_most(
    operation: AccountingOperation,
    refusal: BudgetRefusal,
) -> Result<MoneyUsd, BudgetRefusal> {
    match operation {
        AccountingOperation::CacheRefresh {
            ceiling: Some(ceiling),
        } => Ok(ceiling),
        AccountingOperation::CacheRefresh { ceiling: None }
        | AccountingOperation::Assistant
        | AccountingOperation::Compaction
        | AccountingOperation::Unknown => Err(refusal),
    }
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

    /// A wake cuts the refresh it finds in flight. That must not leave the
    /// turn's spend unknown, as a coding call without its usage does.
    #[test]
    fn a_cut_cache_refresh_counts_at_its_ceiling() -> Result<(), Box<dyn std::error::Error>> {
        let refusal = || BudgetRefusal::Unverifiable("attempt without a priced final usage");
        let ceiling = MoneyUsd::new(0.6)?;
        let refresh = AccountingOperation::CacheRefresh {
            ceiling: Some(ceiling),
        };
        assert_eq!(at_most(refresh, refusal()), Ok(ceiling));
        assert_eq!(
            at_most(
                AccountingOperation::CacheRefresh { ceiling: None },
                refusal()
            ),
            Err(refusal())
        );
        assert_eq!(
            at_most(AccountingOperation::Assistant, refusal()),
            Err(refusal())
        );
        Ok(())
    }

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

    #[test]
    fn a_continued_turn_takes_the_tightest_limit_and_wakes_are_bounded(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let input = |metadata| Input {
            id: String::new(),
            seq: 0,
            metadata,
            queued: false,
        };
        let unset = serde_json::json!({"maxSteps": null, "maxBudgetUsd": null});
        assert_eq!(input(unset).limits(), Ok(InputLimits::default()));
        let cap = |steps| NonZeroU32::new(steps).ok_or("cap");
        assert_eq!(fewest_left([])?, None);
        assert_eq!(fewest_left([(cap(5)?, 1), (cap(9)?, 7)])?, Some(cap(2)?));
        assert!(matches!(
            fewest_left([(cap(9)?, 7), (cap(5)?, 5)]),
            Err(ContinuationRefusal::Steps)
        ));
        let wake = |kind| input(serde_json::json!({"kind": kind}));
        let kinds = [AGENT_RESULT, SHELL_RESULT].into_iter().cycle();
        let mut inputs: Vec<_> = kinds.take(MAX_WAKES).map(wake).collect();
        for kind in [None, Some(AGENT_RESULT), Some(SHELL_RESULT)] {
            assert!(matches!(
                refuse_runaway(kind, &inputs),
                Err(ContinuationRefusal::Wakes)
            ));
        }
        // A user's answer is no part of the cycle, and one that was read starts
        // the count again, as a prompt does. A plugin's claim to be one does not.
        assert!(refuse_runaway(Some(QUESTION_RESULT), &inputs).is_ok());
        let answer = |id: &str| Input {
            id: id.to_owned(),
            ..wake(QUESTION_RESULT)
        };
        inputs.insert(1, answer("msg_plugin"));
        assert!(!inputs[1].continues());
        inputs[1] = answer("msg_question_wake_frm_1");
        assert!(refuse_runaway(None, &inputs).is_ok());
        inputs[1] = input(serde_json::Value::Null);
        assert!(refuse_runaway(None, &inputs).is_ok());
        Ok(())
    }

    #[test]
    fn background_timeout_carries_across_wake_and_does_not_leak_to_next_prompt(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use grapt_session::inbox::{
            AdmitOutcome, AdmitRequest, Inbox, PromoteScope, SyntheticAdmitRequest,
            UserInputOptions,
        };
        let dir = tempfile::tempdir()?;
        let mut store = EventStore::open(&dir.path().join("db.sqlite3"), "bg-carry")?;
        let ids = grapt_store::OsRandomIds::seed()?;
        let auth = grapt_types::DeterministicAuthorities::new(&grapt_store::SystemClock, &ids);
        let project = grapt_types::ProjectId::new("proj_bg").ok_or("project")?;
        let seed = grapt_session::SessionSeed::new(project, dir.path().to_str().ok_or("p")?, "t")?;
        let session = grapt_session::create_session(
            &mut store,
            &auth,
            &seed,
            &mut [&mut grapt_session::SessionListProjector],
        )?
        .session;
        let mut inbox = Inbox::new(store)?;
        let limit = grapt_types::BackgroundTimeout::parse("30m").ok_or("30m")?;
        let admit = |inbox: &mut Inbox,
                     (evt, msg, at): (&str, &str, i64),
                     bg|
         -> Result<u64, Box<dyn std::error::Error>> {
            let req = AdmitRequest {
                event_id: &evt.parse()?,
                session: &session,
                input: &msg.parse()?,
                text: msg,
                delivery: grapt_types::DeliveryMode::Queue,
                resume: true,
                created_ms: at,
            };
            let out = inbox.admit_with_options(
                req,
                UserInputOptions {
                    background_timeout: bg,
                    ..Default::default()
                },
            )?;
            let pr: grapt_types::EventId = format!("{evt}_pr").parse()?;
            let _ = inbox.promote_next(
                &session,
                PromoteScope::InputAtIdle,
                &mut || pr.clone(),
                at + 1,
            )?;
            match out {
                AdmitOutcome::Admitted { seq, .. } => Ok(seq),
                AdmitOutcome::Reconciled { .. } => Err("reconciled".into()),
            }
        };
        let p1_seq = admit(&mut inbox, ("evt_p1", "msg_p1", 1), Some(limit))?;
        assert_eq!(
            origin_background_timeout(inbox.store(), &session, p1_seq),
            Ok(Some(limit))
        );
        let wake_meta =
            serde_json::json!({"kind": SHELL_RESULT, "backgroundTimeoutMs": limit.as_ms()});
        inbox.admit_synthetic(SyntheticAdmitRequest {
            event_id: &"evt_w1".parse()?,
            session: &session,
            input: &"msg_w1".parse()?,
            text: "wake",
            description: None,
            metadata: Some(&wake_meta),
            delivery: grapt_types::DeliveryMode::Steer,
            resume: true,
            created_ms: 3,
        })?;
        let pr: grapt_types::EventId = "evt_w1_pr".parse()?;
        let _ = inbox.promote_next(&session, PromoteScope::InputAtIdle, &mut || pr.clone(), 4)?;
        assert_eq!(
            carried_background_timeout(&continued(inbox.store().connection(), &session)?),
            Ok(Some(limit))
        );
        let _ = admit(&mut inbox, ("evt_p2", "msg_p2", 5), None)?;
        assert_eq!(
            carried_background_timeout(&continued(inbox.store().connection(), &session)?),
            Ok(None)
        );
        Ok(())
    }
}
