//! A read that keeps a prompt cached is counted, and changes nothing
//! else the Session's accounting says.
use super::*;
use grapt_store::event::cache_refresh::{self, RefreshEnded, RefreshStarted};
use grapt_store::event::request_cache::{self, RequestCacheFact};
use grapt_types::request_cache::{RequestCacheFingerprint, RequestComponents};
use grapt_types::MoneyUsd;

const SESSION: &str = "ses_refresh";

fn attempt(name: &str) -> Result<PhysicalAttemptId, &'static str> {
    PhysicalAttemptId::new(name).ok_or("attempt")
}

fn started(conn: &Connection, seq: i64, name: &str) -> TestResult {
    let started = RefreshStarted {
        attempt: attempt(name)?,
        agent: grapt_types::AgentId::new("default").ok_or("agent")?,
        provider: grapt_types::ProviderId::new("anthropic").ok_or("provider")?,
        model: grapt_types::ModelId::new("claude").ok_or("model")?,
        ceiling: Some(MoneyUsd::new(0.5)?),
    };
    let data = cache_refresh::encode_started(&started);
    row(conn, SESSION, seq, "session.cache.refresh.started.1", &data)
}

fn observed(name: &str, count: u64) -> Result<UsageObservedFact, Box<dyn std::error::Error>> {
    let field = |count| TokenCount::new(count).map(UsageField::reported);
    let usage = AttemptUsage::observed(
        field(count)?,
        field(0)?,
        field(1)?,
        UsageField::ABSENT,
        field(count)?,
        field(0)?,
        UsageField::ABSENT,
        UsageObservationPhase::Terminal,
    );
    Ok(UsageObservedFact::new(attempt(name)?, usage))
}

fn ended(conn: &Connection, seq: i64, name: &str, count: Option<u64>) -> TestResult {
    let ended = RefreshEnded {
        attempt: attempt(name)?,
        usage: count.map(|count| observed(name, count)).transpose()?,
    };
    let data = cache_refresh::encode_ended(&ended);
    row(conn, SESSION, seq, "session.cache.refresh.ended.1", &data)
}

fn sent(conn: &Connection, seq: i64, name: &str, step: u32) -> TestResult {
    let components = RequestComponents {
        target: [1; 32],
        cache_key: [2; 32],
        routing: [3; 32],
        tools: [4; 32],
        instructions: [5; 32],
        options: [6; 32],
        input: [7; 32],
    };
    let fact = RequestCacheFact {
        attempt: attempt(name)?,
        step: StepNumber::new(step).ok_or("step")?,
        fingerprint: RequestCacheFingerprint::new(components, vec![[8; 32]], 1),
    };
    let data = request_cache::encode(&fact);
    row(conn, SESSION, seq, "session.request.cache.1", &data)
}

#[test]
fn a_cache_refresh_is_one_billed_call_outside_the_conversation() -> TestResult {
    let conn = Fixture::new("cache-refresh")?;
    schema(&conn)?;
    sent(&conn, 0, "pat_first", 1)?;
    open(&conn, SESSION, 1, "pat_first", 1)?;
    started(&conn, 2, "pat_warm")?;
    ended(&conn, 3, "pat_warm", Some(900))?;
    started(&conn, 4, "pat_refused")?;
    ended(&conn, 5, "pat_refused", None)?;
    started(&conn, 6, "pat_cut")?;
    sent(&conn, 7, "pat_second", 2)?;
    let snapshot = conn.read(SESSION)?;
    let find = |name: &str| {
        let mut attempts = snapshot.attempts.iter();
        attempts.find(|found| found.attempt.as_str() == name)
    };
    for (name, read, unbilled, ended) in [
        ("pat_warm", Some(900), false, true),
        ("pat_refused", None, true, true),
        // Cut before its answer: what it billed is unknown.
        ("pat_cut", None, false, false),
    ] {
        let call = find(name).ok_or("refresh absent")?;
        let ceiling = Some(MoneyUsd::new(0.5)?);
        assert_eq!(
            call.operation,
            AccountingOperation::CacheRefresh { ceiling }
        );
        assert_eq!(call.usage.cache_read().map(|f| f.count().value()), read);
        assert_eq!((call.unbilled, call.terminal_observed), (unbilled, ended));
        assert!(call.send_permitted && call.step.is_none() && call.opening.is_some());
        let selection = call.selection.as_ref().ok_or("selection")?;
        assert_eq!(selection.model().as_str(), "claude");
    }
    // The next coding request is still compared with the one before it.
    let second = find("pat_second");
    assert!(
        second.is_none(),
        "a request without a message is no attempt"
    );
    assert_eq!(snapshot.attempts.len(), 4);
    conn.finish()
}

#[test]
fn a_refresh_that_ends_twice_or_unstarted_is_refused() -> TestResult {
    for (name, unstarted) in [("twice", false), ("unstarted", true)] {
        let conn = Fixture::new(&format!("cache-refresh-{name}"))?;
        schema(&conn)?;
        if !unstarted {
            started(&conn, 0, "pat_warm")?;
            ended(&conn, 1, "pat_warm", None)?;
        }
        ended(&conn, 2, "pat_warm", None)?;
        assert!(conn.read(SESSION).is_err(), "{name}");
        conn.finish()?;
    }
    for bad in [
        "session.cache.refresh.started.2",
        "session.cache.refresh.started.extra.1",
    ] {
        let conn = Fixture::new("cache-refresh-unsupported")?;
        schema(&conn)?;
        row(&conn, SESSION, 0, bad, &serde_json::json!({}))?;
        let error = conn.read(SESSION).err().ok_or("expected unsupported")?;
        assert!(
            error
                .to_string()
                .contains("unsupported cache refresh version"),
            "{bad}: {error}"
        );
        conn.finish()?;
    }
    Ok(())
}
