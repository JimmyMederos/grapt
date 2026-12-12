//! Usage by day, read over loopback HTTP from a real application's Session.
use super::read_isolation::{get, service};
use super::*;

/// Each path's status line and JSON body, read from one host.
async fn usage(paths: &[&str]) -> Result<Vec<(String, serde_json::Value)>, String> {
    let (_fixture, app, _driver) = long_session("usage-days").await?;
    let host = grapt_api::PreparedApiHost::new(
        crate::compose_host::bind_loopback()
            .await
            .map_err(|error| error.to_string())?,
        service(&app)?,
        crate::compose_host::host_limits().map_err(|error| error.to_string())?,
        Arc::new(grapt_api::TokioDeadlineDriver),
    )
    .map_err(|error| error.to_string())?
    .start();
    let mut responses = Vec::new();
    for path in paths {
        responses.push(get(host.ready().observed_address(), path).await);
    }
    host.stop().await;
    responses
        .into_iter()
        .map(|response| {
            let response = response?;
            let (head, body) = response.split_once("\r\n\r\n").ok_or("no HTTP body")?;
            let status = head.lines().next().unwrap_or_default().to_owned();
            Ok((status, serde_json::from_str(body).unwrap_or_default()))
        })
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn usage_days_count_each_attempt_once_and_refuse_bad_spans() -> Result<(), String> {
    let refused = [
        "/api/usage/days?from=2026-09-02&to=2026-09-01",
        "/api/usage/days?from=2025-01-01&to=2026-09-01",
        "/api/usage/days?from=2026-02-30",
        "/api/usage/days?from=yesterday",
        "/api/usage/days?days=7",
    ];
    let mut paths = vec!["/api/usage/days?from=2026-08-30&to=2026-09-02"];
    paths.extend(refused);
    let responses = usage(&paths).await?;
    for ((status, body), path) in responses.iter().skip(1).zip(refused) {
        assert!(
            status.starts_with("HTTP/1.1 400 "),
            "{path}: {status} {body}"
        );
    }
    let (status, body) = responses.first().ok_or("no response")?;
    assert!(status.starts_with("HTTP/1.1 200 "), "{status}: {body}");
    assert_eq!(body["from"], "2026-08-30");
    assert_eq!(body["to"], "2026-09-02");
    assert_eq!(body["sessions"], 1);
    assert_eq!(body["unreadable"], 0);
    assert_eq!(body["truncated"], false);
    let days = body["days"].as_array().ok_or("days")?;
    let dates: Vec<&str> = days.iter().filter_map(|day| day["date"].as_str()).collect();
    // Before the first recorded day nothing is claimed; after it, a day with
    // no call is a quiet day, not a missing one.
    assert_eq!(dates, ["2026-09-01", "2026-09-02"], "{body}");
    assert_eq!(days[1]["models"], serde_json::json!([]));
    let models = days[0]["models"].as_array().ok_or("models")?;
    let sum = |key: &str| {
        models
            .iter()
            .filter_map(|row| row[key].as_u64())
            .sum::<u64>()
    };
    // Thirty Steps, one physical attempt each: thirty calls. They reported
    // no usage, so none is priced and no token is invented for them.
    assert_eq!(sum("calls"), 30, "{body}");
    assert_eq!(sum("missingUsage"), 30, "{body}");
    assert_eq!(sum("priced"), 0, "{body}");
    assert_eq!(sum("output") + sum("cacheRead") + sum("otherInput"), 0);
    Ok(())
}
