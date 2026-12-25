//! Usage this device recorded, by UTC day and model, folded read-only from each
//! local Session's accounting snapshot. Nothing is persisted or estimated here
//! beyond the per-attempt catalog estimate the Session cost already uses.
use super::{application_read::ApplicationRead, session_cost, ServerApplication};
use grapt_api::wire::{
    ApplicationFuture, InvalidRequestErrorDto, UsageDaysQuery, UsageDaysResponseDto,
    MAX_USAGE_DAYS, MAX_USAGE_DAY_MODELS,
};
use grapt_session::history::{
    accounting::{AccountingAttempt, AccountingOperation},
    SessionHistoryStore,
};
use grapt_session::{
    ParentFilter, SessionListCriteria, SessionListDirection, SessionListLimits, SessionListOrder,
    SessionListScope,
};
use grapt_types::{ClockAuthority, PhysicalAttemptId, SessionId};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tokio::time::Instant;

use super::support::invalid;

#[derive(Debug, thiserror::Error)]
enum UsageDaysError {
    #[error("{0}")]
    List(#[from] grapt_session::SessionListError),
    #[error("{0}")]
    Snapshot(#[from] grapt_store::read_snapshot::ReadSnapshotError),
    #[error("{0}")]
    History(#[from] grapt_session::history::accounting::AccountingError),
    #[error("{0}")]
    Pricing(#[from] grapt_engine::usage_accounting::pricing::PriceError),
    #[error("{0}")]
    Encode(#[from] serde_json::Error),
}

/// Days read when the caller names no start: 26 weeks.
const DEFAULT_DAYS: i64 = 182;
/// The most Sessions one read folds; the rest are reported as truncated.
const MAX_SESSIONS: usize = 2048;
const DAY_MS: i64 = 86_400_000;
/// How long one read may fold before it reports the rest as truncated, so a
/// large store never holds a reader, or the writer, for long.
const FOLD_BUDGET: Duration = Duration::from_secs(1);
/// Sessions listed per page, within the production page bound of 128.
const PAGE_ROWS: usize = 100;
/// The row that holds a day's models past its bound.
const OTHER_MODELS: &str = "other models";

pub(crate) fn read(
    application: &ServerApplication,
    query: UsageDaysQuery,
) -> ApplicationFuture<UsageDaysResponseDto, InvalidRequestErrorDto> {
    let today = application.clock.now().as_millis().div_euclid(DAY_MS);
    let span = match Span::of(&query, today) {
        Ok(span) => span,
        Err(error) => return Box::pin(async move { Err(invalid(error)) }),
    };
    application.read_projection(move |read| fold(read, span).map_err(invalid), invalid)
}

/// The inclusive UTC days a read covers, as days since 1970-01-01.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    first: i64,
    last: i64,
}

impl Span {
    fn of(query: &UsageDaysQuery, today: i64) -> Result<Self, &'static str> {
        let day = |value: &Option<String>, field| {
            value
                .as_deref()
                .map(|value| parse_date(value).ok_or(field))
                .transpose()
        };
        let to = day(&query.to, "to is not a calendar date")?.unwrap_or(today);
        let from =
            day(&query.from, "from is not a calendar date")?.unwrap_or(to - (DEFAULT_DAYS - 1));
        if from > to {
            return Err("from is after to");
        }
        if to - from >= MAX_USAGE_DAYS as i64 {
            return Err("usage days span more than 366 days");
        }
        Ok(Self {
            first: from,
            last: to,
        })
    }

    fn holds(self, day: i64) -> bool {
        (self.first..=self.last).contains(&day)
    }
}

/// One model's calls on one day.
#[derive(Clone, Debug, Default, PartialEq)]
struct Row {
    calls: u64,
    priced: u64,
    missing_usage: u64,
    cache_read: u64,
    cache_write: Option<u64>,
    other_input: u64,
    output: u64,
    usd: f64,
}

impl Row {
    fn merge(&mut self, other: &Row) {
        self.calls += other.calls;
        self.priced += other.priced;
        self.missing_usage += other.missing_usage;
        self.cache_read += other.cache_read;
        self.cache_write = match (self.cache_write, other.cache_write) {
            (None, None) => None,
            (left, right) => Some(left.unwrap_or(0) + right.unwrap_or(0)),
        };
        self.other_input += other.other_input;
        self.output += other.output;
        self.usd += other.usd;
    }
}

/// What a read found, before it is put on the wire.
#[derive(Debug, Default, PartialEq)]
struct Fold {
    days: BTreeMap<i64, BTreeMap<String, Row>>,
    sessions: u64,
    unreadable: u64,
    undated: u64,
    truncated: bool,
    seen: BTreeSet<PhysicalAttemptId>,
}

impl Fold {
    /// Count one physical attempt once, on the UTC day it completed. A
    /// compaction call or a retry is its own attempt and its own call. A fork
    /// lists the attempts it inherited with the same day and model as its
    /// parent; whichever Session is folded first (newest first, so usually the
    /// fork) counts it, and `seen` keeps it to one call.
    fn attempt(&mut self, span: Span, attempt: &AccountingAttempt, usd: Option<f64>) {
        if !self.seen.insert(attempt.attempt.clone()) {
            return;
        }
        let Some(at) = attempt
            .completed_at
            .map(|at| at.as_millis())
            .or(attempt.opening.as_ref().map(|at| at.created_ms))
            .or(attempt.request_cache.as_ref().map(|at| at.admitted_ms))
        else {
            self.undated += 1;
            return;
        };
        let day = at.div_euclid(DAY_MS);
        if !span.holds(day) {
            return;
        }
        let model = attempt.selection.as_ref().map_or_else(
            || "unknown model".to_owned(),
            |selection| format!("{}/{}", selection.provider(), selection.model()),
        );
        let row = self.days.entry(day).or_default().entry(model).or_default();
        row.calls += 1;
        if let Some(usd) = usd {
            row.priced += 1;
            row.usd += usd;
        }
        let usage = &attempt.usage;
        if !grapt_engine::usage_accounting::pricing::final_usage(usage) {
            if !(attempt.unbilled
                && matches!(attempt.operation, AccountingOperation::CacheRefresh { .. }))
            {
                row.missing_usage += 1;
            }
            return;
        }
        let count = |field: Option<&grapt_types::ReconciledUsageField>| {
            field.map_or(0, |field| field.count().value())
        };
        row.cache_read += count(usage.cache_read());
        row.cache_write = Some(row.cache_write.unwrap_or(0) + count(usage.cache_write()));
        row.other_input += count(usage.input_fresh());
        row.output += count(usage.output());
    }

    /// Every day from the first recorded one to the end of the span that
    /// recorded no call is a quiet day, but only when every Session was read
    /// and every call dated: a gap in what was read, or a call that could
    /// belong to any day, is no evidence of a quiet day.
    fn quiet_days(&mut self, span: Span) {
        if self.unreadable > 0 || self.truncated || self.undated > 0 {
            return;
        }
        let Some(first) = self.days.keys().next().copied() else {
            return;
        };
        for day in first..=span.last {
            self.days.entry(day).or_default();
        }
    }

    /// Fold each Session in turn until `spent` says the budget is gone; the
    /// Sessions left are reported as truncated, never as quiet.
    fn each<S, E>(
        &mut self,
        sessions: impl IntoIterator<Item = S>,
        mut spent: impl FnMut() -> bool,
        mut one: impl FnMut(&mut Self, S) -> Result<(), E>,
    ) -> Result<(), E> {
        for session in sessions {
            if spent() {
                self.truncated = true;
                return Ok(());
            }
            self.sessions += 1;
            one(self, session)?;
        }
        Ok(())
    }

    fn response(self, span: Span) -> Result<UsageDaysResponseDto, serde_json::Error> {
        let days: Vec<Value> = self
            .days
            .into_iter()
            .map(|(day, models)| {
                let models: Vec<Value> = bounded(models)
                    .into_iter()
                    .map(|(model, row)| {
                        let mut value = json!({
                            "model": model,
                            "calls": row.calls,
                            "priced": row.priced,
                            "missingUsage": row.missing_usage,
                            "cacheRead": row.cache_read,
                            "otherInput": row.other_input,
                            "output": row.output,
                            "estimatedUsd": row.usd,
                        });
                        if let Some(write) = row.cache_write {
                            value["cacheWrite"] = json!(write);
                        }
                        value
                    })
                    .collect();
                json!({"date": format_date(day), "models": models})
            })
            .collect();
        serde_json::from_value(json!({
            "from": format_date(span.first),
            "to": format_date(span.last),
            "sessions": self.sessions,
            "unreadable": self.unreadable,
            "undated": self.undated,
            "truncated": self.truncated,
            "days": days,
        }))
    }
}

/// A day's models within the wire bound: the busiest keep their own row and
/// the rest are summed into one, so no call is dropped.
fn bounded(models: BTreeMap<String, Row>) -> Vec<(String, Row)> {
    if models.len() <= MAX_USAGE_DAY_MODELS {
        return models.into_iter().collect();
    }
    let mut rows: Vec<(String, Row)> = models.into_iter().collect();
    rows.sort_by(|left, right| right.1.calls.cmp(&left.1.calls).then(left.0.cmp(&right.0)));
    let mut other = Row::default();
    for (_, row) in rows.split_off(MAX_USAGE_DAY_MODELS - 1) {
        other.merge(&row);
    }
    rows.push((OTHER_MODELS.to_owned(), other));
    rows
}

fn fold(
    read: &ApplicationRead<'_, '_>,
    span: Span,
) -> Result<UsageDaysResponseDto, UsageDaysError> {
    let deadline = Instant::now() + FOLD_BUDGET;
    let mut fold = Fold::default();
    let (sessions, unlisted, truncated) = sessions(read)?;
    fold.unreadable += unlisted;
    fold.truncated = truncated;
    let start_ms = span.first.saturating_mul(DAY_MS);
    fold.each(
        sessions,
        || Instant::now() >= deadline,
        |fold, session| -> Result<(), UsageDaysError> {
            match last_event_ms(read, &session) {
                Ok(Some(last)) if last >= start_ms => {}
                Ok(_) => return Ok(()),
                Err(_) => {
                    fold.unreadable += 1;
                    return Ok(());
                }
            }
            let Ok(snapshot) = session_cost::accounting(read, &session) else {
                fold.unreadable += 1;
                return Ok(());
            };
            if !snapshot.enumeration_complete {
                fold.unreadable += 1;
            }
            for attempt in &snapshot.attempts {
                let usd = session_cost::attempt_cost(read.app(), attempt)?;
                fold.attempt(span, attempt, usd.map(|amount| amount.amount()));
            }
            Ok(())
        },
    )?;
    fold.quiet_days(span);
    Ok(fold.response(span)?)
}

/// Every listed Session, newest first, up to the bound; how many rows could
/// not be listed; and whether the bound cut the list short.
fn sessions(read: &ApplicationRead<'_, '_>) -> Result<(Vec<SessionId>, u64, bool), UsageDaysError> {
    let limits = SessionListLimits::production();
    let mut criteria = SessionListCriteria::new(
        SessionListScope::All,
        None,
        None,
        ParentFilter::Any,
        SessionListOrder::Descending,
        SessionListDirection::Next,
        None,
        PAGE_ROWS,
        limits,
    )?;
    let mut sessions = Vec::new();
    let mut unlisted = 0;
    loop {
        let page = {
            let mut inbox = read.inbox();
            grapt_session::SessionListStore::over(inbox.store_mut()).list(&criteria)?
        };
        unlisted += page.degraded().len() as u64;
        for item in page.items() {
            if sessions.len() == MAX_SESSIONS {
                return Ok((sessions, unlisted, true));
            }
            sessions.push(item.key.session_id().clone());
        }
        let after = page
            .continue_after()
            .cloned()
            .or_else(|| page.items().last().map(|item| (&item.key).into()));
        match after {
            Some(after) if !page.items().is_empty() || page.continue_after().is_some() => {
                criteria.anchor = Some(after);
            }
            _ => return Ok((sessions, unlisted, false)),
        }
    }
}

fn last_event_ms(
    read: &ApplicationRead<'_, '_>,
    session: &SessionId,
) -> Result<Option<i64>, UsageDaysError> {
    let mut inbox = read.inbox();
    let source = inbox.store_mut().pooled_read_snapshot()?;
    Ok(SessionHistoryStore::last_event_ms(&source, session)?)
}

/// Days since 1970-01-01 of a `YYYY-MM-DD` proleptic Gregorian date.
fn parse_date(text: &str) -> Option<i64> {
    let mut parts = text.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || day < 1 {
        return None;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let length = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (day <= length).then(|| days_from_civil(year, month, day))
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let of_cycle = of_era * 365 + of_era / 4 - of_era / 100 + of_year;
    era * 146_097 + of_cycle - 719_468
}

fn format_date(days: i64) -> String {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let of_cycle = shifted - era * 146_097;
    let of_era = (of_cycle - of_cycle / 1460 + of_cycle / 36_524 - of_cycle / 146_096) / 365;
    let of_year = of_cycle - (365 * of_era + of_era / 4 - of_era / 100);
    let shifted_month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests;
