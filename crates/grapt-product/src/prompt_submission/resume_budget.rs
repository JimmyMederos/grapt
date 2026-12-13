//! The USD limit an interrupted turn carries into its automatic resume: the
//! limit its prompt set, less what the turn has durably billed since. A spend
//! that cannot be read never resumes the turn without its limit.

use grapt_store::EventStore;
use grapt_types::{MoneyUsd, SessionId, UsdLimit};

use crate::application::{attempt_cost, pooled_accounting, ServerApplication};

/// Why an interrupted turn is not resumed under its USD limit.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum BudgetRefusal {
    /// The turn already billed its whole limit.
    Spent { limit: UsdLimit, spent: MoneyUsd },
    /// What the turn billed, or what it may bill, could not be read; the
    /// cause names the record that was missing or unreadable.
    Unverifiable(&'static str),
}

impl BudgetRefusal {
    /// The durable reason recorded on the resume row.
    pub(super) fn reason(&self) -> &'static str {
        match self {
            Self::Spent { .. } => "usd_budget_spent",
            Self::Unverifiable(_) => "usd_budget_unverifiable",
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
    let Some(limit) = origin_limit(store, session, origin_seq)? else {
        return Ok(None);
    };
    let spent = spent_since(application, session, origin_seq)?;
    UsdLimit::new(limit.amount().amount() - spent.amount())
        .filter(|remaining| remaining.amount() > MoneyUsd::ZERO)
        .map(Some)
        .ok_or(BudgetRefusal::Spent { limit, spent })
}

/// The `maxBudgetUsd` the turn's own prompt was admitted with.
fn origin_limit(
    store: &EventStore,
    session: &SessionId,
    origin_seq: u64,
) -> Result<Option<UsdLimit>, BudgetRefusal> {
    let seq = i64::try_from(origin_seq).map_err(|_| BudgetRefusal::Unverifiable("origin seq"))?;
    let metadata: Option<String> = store
        .connection()
        .query_row(
            "SELECT CASE WHEN json_valid(data) THEN json_extract(data, '$.input.data.metadata') END
             FROM event
             WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND seq = ?2
               AND type = 'session.input.admitted.1'",
            rusqlite::params![session.as_str(), seq],
            |row| row.get(0),
        )
        .map_err(|_| BudgetRefusal::Unverifiable("origin prompt"))?;
    let metadata = metadata
        .map(|raw| serde_json::from_str::<serde_json::Value>(&raw))
        .transpose()
        .map_err(|_| BudgetRefusal::Unverifiable("origin metadata"))?;
    grapt_session::inbox::admission::options::max_budget_usd(metadata.as_ref())
        .map_err(|_| BudgetRefusal::Unverifiable("origin budget"))
}

/// Every attempt the turn sent after its prompt, at catalog API rates. An
/// attempt sent without a priced, final usage makes the whole spend unknown.
fn spent_since(
    application: &ServerApplication,
    session: &SessionId,
    origin_seq: u64,
) -> Result<MoneyUsd, BudgetRefusal> {
    let snapshot = pooled_accounting(application, session).map_err(|error| {
        crate::server_log::warn(format_args!(
            "session {session}: turn spend unreadable detail={error}"
        ));
        BudgetRefusal::Unverifiable("attempt accounting")
    })?;
    if !snapshot.enumeration_complete {
        return Err(BudgetRefusal::Unverifiable("attempt enumeration"));
    }
    if !snapshot.operational_coverage_complete {
        return Err(BudgetRefusal::Unverifiable("attempt coverage"));
    }
    let mut spent = MoneyUsd::ZERO;
    for attempt in &snapshot.attempts {
        let opened = attempt.opening.as_ref().map(|position| position.seq);
        if !attempt.send_permitted || opened.is_some_and(|seq| seq <= origin_seq) {
            continue;
        }
        let cost = attempt_cost(application, attempt)
            .map_err(|_| BudgetRefusal::Unverifiable("attempt price"))?
            .ok_or(BudgetRefusal::Unverifiable(
                "attempt without a priced final usage",
            ))?;
        spent = spent
            .checked_add(cost)
            .map_err(|_| BudgetRefusal::Unverifiable("spend total"))?;
    }
    Ok(spent)
}
