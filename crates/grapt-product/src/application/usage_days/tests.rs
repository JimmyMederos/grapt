use super::*;
use grapt_session::history::accounting::AccountingOperation;
use grapt_store::event::session_message::AssistantSelection;
use grapt_store::event::session_step_observed::CompletionObservedAt;
use grapt_types::{
    AttemptUsage, Timestamp, TokenCount, UsageField, UsageObservationPhase as Phase,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// 2026-09-01 in days since 1970-01-01.
const DAY: i64 = 20_697;

fn counts(read: u64, write: u64, fresh: u64, output: u64) -> Result<AttemptUsage, String> {
    let field = |count| {
        TokenCount::new(count)
            .map(UsageField::reported)
            .map_err(|error| error.to_string())
    };
    Ok(AttemptUsage::observed(
        UsageField::ABSENT,
        field(fresh)?,
        field(output)?,
        UsageField::ABSENT,
        field(read)?,
        field(write)?,
        UsageField::ABSENT,
        Phase::Terminal,
    ))
}

struct Call {
    id: &'static str,
    day: Option<i64>,
    model: Option<&'static str>,
    usage: Option<AttemptUsage>,
    operation: AccountingOperation,
    unbilled: bool,
}

impl Call {
    fn new(id: &'static str, day: i64) -> Self {
        Self {
            id,
            day: Some(day),
            model: Some("model-a"),
            usage: None,
            operation: AccountingOperation::Assistant,
            unbilled: false,
        }
    }

    fn attempt(self) -> Result<AccountingAttempt, Box<dyn std::error::Error>> {
        let selection = self
            .model
            .map(|model| -> Result<_, Box<dyn std::error::Error>> {
                Ok(AssistantSelection::new(
                    grapt_types::AgentId::new("agt_usage").ok_or("agent")?,
                    grapt_types::ProviderId::new("provider").ok_or("provider")?,
                    grapt_types::ModelId::new(model).ok_or("model")?,
                    None,
                ))
            })
            .transpose()?;
        Ok(AccountingAttempt {
            attempt: PhysicalAttemptId::new(self.id).ok_or("attempt")?,
            request_cache: None,
            operation: self.operation,
            send_permitted: true,
            unbilled: self.unbilled,
            terminal_observed: true,
            step: None,
            selection,
            usage: grapt_types::usage::reconcile_usage(self.usage.as_slice())?,
            opening: None,
            first_block: None,
            step_terminal: None,
            completed_at: self.day.and_then(|day| {
                CompletionObservedAt::new(Timestamp::from_millis(day * DAY_MS + 1))
            }),
        })
    }
}

fn span(first: i64, last: i64) -> Span {
    Span { first, last }
}

#[test]
fn every_attempt_is_one_call_once_and_unknowns_stay_unknown() -> TestResult {
    let mut fold = Fold::default();
    let range = span(DAY - 6, DAY + 1);
    let priced = Call {
        usage: Some(counts(800, 50, 150, 40)?),
        ..Call::new("pat_priced", DAY)
    };
    // A retry is its own physical attempt; it is a second call.
    let retry = Call {
        usage: Some(counts(0, 0, 100, 10)?),
        ..Call::new("pat_retry", DAY)
    };
    let compaction = Call {
        usage: Some(counts(0, 0, 400, 30)?),
        operation: AccountingOperation::Compaction,
        ..Call::new("pat_compaction", DAY)
    };
    let unreported = Call::new("pat_unreported", DAY);
    let refused_refresh = Call {
        operation: AccountingOperation::CacheRefresh {
            ceiling: Some(grapt_types::MoneyUsd::new(0.5)?),
        },
        unbilled: true,
        ..Call::new("pat_refused_refresh", DAY)
    };
    let other_model = Call {
        model: None,
        ..Call::new("pat_unselected", DAY - 2)
    };
    fold.attempt(range, &priced.attempt()?, Some(0.25));
    fold.attempt(range, &retry.attempt()?, None);
    fold.attempt(range, &compaction.attempt()?, Some(0.5));
    fold.attempt(range, &unreported.attempt()?, None);
    fold.attempt(range, &refused_refresh.attempt()?, Some(0.0));
    fold.attempt(range, &other_model.attempt()?, None);
    // The same attempt read again, as a fork's inherited copy, adds nothing.
    let again = Call {
        usage: Some(counts(800, 50, 150, 40)?),
        ..Call::new("pat_priced", DAY)
    };
    fold.attempt(range, &again.attempt()?, Some(0.25));
    // Outside the span, and without any time, nothing lands on a day.
    fold.attempt(range, &Call::new("pat_old", DAY - 30).attempt()?, Some(1.0));
    let undated = Call {
        day: None,
        ..Call::new("pat_undated", DAY)
    };
    fold.attempt(range, &undated.attempt()?, None);

    assert_eq!(fold.undated, 1);
    let day = fold.days.get(&DAY).ok_or("day")?;
    let row = day.get("provider/model-a").ok_or("model row")?;
    assert_eq!(
        *row,
        Row {
            calls: 5,
            priced: 3,
            missing_usage: 1,
            cache_read: 800,
            cache_write: Some(50),
            other_input: 650,
            output: 80,
            usd: 0.75,
        }
    );
    let unselected = fold.days.get(&(DAY - 2)).ok_or("earlier day")?;
    assert_eq!(
        unselected.get("unknown model").map(|row| row.calls),
        Some(1)
    );
    assert!(!fold.days.contains_key(&(DAY - 30)));
    Ok(())
}

#[test]
fn quiet_days_follow_the_first_record_only_when_every_session_was_read() -> TestResult {
    let range = span(DAY - 5, DAY + 2);
    let call = Call::new("pat_one", DAY - 1).attempt()?;
    let mut complete = Fold::default();
    complete.attempt(range, &call, None);
    complete.quiet_days(range);
    let days: Vec<i64> = complete.days.keys().copied().collect();
    assert_eq!(days, [DAY - 1, DAY, DAY + 1, DAY + 2]);
    assert!(complete.days.get(&DAY).is_some_and(BTreeMap::is_empty));

    for gap in [
        Fold {
            unreadable: 1,
            ..Fold::default()
        },
        Fold {
            truncated: true,
            ..Fold::default()
        },
    ] {
        let mut fold = gap;
        fold.attempt(range, &call, None);
        fold.quiet_days(range);
        assert_eq!(fold.days.keys().copied().collect::<Vec<_>>(), [DAY - 1]);
    }
    let mut empty = Fold::default();
    empty.quiet_days(range);
    assert!(empty.days.is_empty(), "no record claims no quiet day");
    Ok(())
}

#[test]
fn an_undated_call_withholds_quiet_days() -> TestResult {
    let range = span(DAY, DAY + 3);
    let mut fold = Fold::default();
    fold.attempt(range, &Call::new("pat_dated", DAY).attempt()?, None);
    let undated = Call {
        day: None,
        ..Call::new("pat_undated", DAY)
    };
    fold.attempt(range, &undated.attempt()?, None);
    fold.quiet_days(range);
    assert_eq!(fold.undated, 1);
    assert_eq!(fold.days.keys().copied().collect::<Vec<_>>(), [DAY]);
    Ok(())
}

#[test]
fn a_spent_budget_stops_folding_and_reports_truncated() -> TestResult {
    let range = span(DAY, DAY + 3);
    let calls = (0..5)
        .map(|n| Call::new(["pat_0", "pat_1", "pat_2", "pat_3", "pat_4"][n], DAY).attempt())
        .collect::<Result<Vec<_>, _>>()?;
    let run = |budget: usize| -> Result<Fold, String> {
        let mut fold = Fold::default();
        let mut checks = 0;
        fold.each(
            &calls,
            || {
                checks += 1;
                checks > budget
            },
            |fold, call| -> Result<(), String> {
                fold.attempt(range, call, None);
                Ok(())
            },
        )?;
        fold.quiet_days(range);
        Ok(fold)
    };
    let cut = run(2)?;
    assert_eq!((cut.sessions, cut.truncated), (2, true));
    assert_eq!(
        cut.days
            .get(&DAY)
            .and_then(|day| day.get("provider/model-a"))
            .map(|row| row.calls),
        Some(2)
    );
    assert_eq!(
        cut.days.keys().copied().collect::<Vec<_>>(),
        [DAY],
        "a cut-short read claims no quiet day"
    );
    let whole = run(usize::MAX)?;
    assert_eq!((whole.sessions, whole.truncated), (5, false));
    assert_eq!(
        whole.days.keys().copied().collect::<Vec<_>>(),
        [DAY, DAY + 1, DAY + 2, DAY + 3]
    );
    Ok(())
}

#[test]
fn a_crowded_day_folds_extra_models_without_losing_a_call() -> TestResult {
    let mut models = BTreeMap::new();
    for index in 0..(MAX_USAGE_DAY_MODELS + 5) {
        models.insert(
            format!("model-{index:02}"),
            Row {
                calls: index as u64 + 1,
                usd: 0.5,
                ..Row::default()
            },
        );
    }
    let total: u64 = models.values().map(|row| row.calls).sum();
    let rows = bounded(models);
    assert_eq!(rows.len(), MAX_USAGE_DAY_MODELS);
    assert_eq!(rows.iter().map(|(_, row)| row.calls).sum::<u64>(), total);
    let (name, other) = rows.last().ok_or("other row")?;
    assert_eq!(name, OTHER_MODELS);
    assert_eq!(other.calls, (1..=6).sum::<u64>());
    assert!((other.usd - 3.0).abs() < 1e-9);
    Ok(())
}

#[test]
fn the_wire_keeps_quiet_days_empty_and_omits_an_unknown_cache_write() -> TestResult {
    let range = span(DAY, DAY + 1);
    let mut fold = Fold::default();
    fold.attempt(range, &Call::new("pat_unreported", DAY).attempt()?, None);
    fold.quiet_days(range);
    let value = serde_json::to_value(fold.response(range)?)?;
    assert_eq!(value["from"], "2026-09-01");
    assert_eq!(value["to"], "2026-09-02");
    let row = &value["days"][0]["models"][0];
    assert_eq!(row["missingUsage"], 1);
    assert_eq!(row["estimatedUsd"], 0.0);
    assert!(row.get("cacheWrite").is_none(), "{row}");
    assert_eq!(value["days"][1]["models"], serde_json::json!([]));
    Ok(())
}

#[test]
fn spans_default_to_26_weeks_and_dates_round_trip_the_calendar() {
    let today = DAY;
    assert_eq!(
        Span::of(&UsageDaysQuery::default(), today),
        Ok(span(today - 181, today))
    );
    let query = |from: &str, to: &str| UsageDaysQuery {
        from: Some(from.into()),
        to: Some(to.into()),
    };
    assert!(Span::of(&query("2026-09-02", "2026-09-01"), today).is_err());
    assert!(Span::of(&query("2025-08-31", "2026-09-01"), today).is_err());
    assert!(Span::of(&query("2025-09-01", "2026-09-01"), today).is_ok());
    for text in [
        "1970-01-01",
        "2000-02-29",
        "2024-12-31",
        "2026-09-01",
        "2100-03-01",
    ] {
        assert_eq!(parse_date(text).map(format_date).as_deref(), Some(text));
    }
    assert_eq!(parse_date("2026-09-01"), Some(DAY));
    for bad in [
        "2026-02-29",
        "2100-02-29",
        "2026-13-01",
        "2026-04-31",
        "2026-00-10",
    ] {
        assert_eq!(parse_date(bad), None, "{bad}");
    }
}
