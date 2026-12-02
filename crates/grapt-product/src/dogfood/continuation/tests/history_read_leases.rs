//! A saturated reader pool never fails a committed write's acknowledgment,
//! never parks the async runtime, and no reader lease spans a history walk.
use super::read_isolation::{get, service};
use super::{long_session, text_step};
use crate::dogfood::ServerApplication;
use base64::Engine;
use grapt_store::read_pool::{ReadLease, ReadPool, READ_CAPACITY};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn pool(app: &ServerApplication) -> Result<ReadPool, String> {
    app.inbox
        .lock()
        .map_err(|_| "inbox mutex poisoned")?
        .store()
        .read_pool()
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "file reader pool absent".to_owned())
}

/// Take every reader without waiting; `None` when one was already in use.
fn every_reader(pool: &ReadPool) -> Option<Vec<ReadLease>> {
    (0..READ_CAPACITY)
        .map(|_| pool.checkout_within(|| Duration::ZERO).ok())
        .collect()
}

async fn start(
    app: &Arc<ServerApplication>,
) -> Result<(grapt_api::RunningApiHost, SocketAddr), String> {
    let host = grapt_api::PreparedApiHost::new(
        crate::compose_host::bind_loopback()
            .await
            .map_err(|error| error.to_string())?,
        service(app)?,
        crate::compose_host::host_limits().map_err(|error| error.to_string())?,
        Arc::new(grapt_api::TokioDeadlineDriver),
    )
    .map_err(|error| error.to_string())?
    .start();
    let address = host.ready().observed_address();
    Ok((host, address))
}

async fn send(address: SocketAddr, method: &str, path: &str, body: &str) -> Result<String, String> {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .map_err(|error| error.to_string())?;
    let credential =
        base64::engine::general_purpose::STANDARD.encode("reader:synthetic-reader-secret");
    stream
        .write_all(format!(
            "{method} {path} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Basic {credential}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ).as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    let mut response = Vec::new();
    stream
        .take(1024 * 1024)
        .read_to_end(&mut response)
        .await
        .map_err(|error| error.to_string())?;
    String::from_utf8(response).map_err(|error| error.to_string())
}

#[tokio::test(flavor = "current_thread")]
async fn fork_and_create_acknowledgments_do_not_need_a_free_reader() -> Result<(), String> {
    let (fixture, app, _driver) = long_session("ack-without-reader").await?;
    let (host, address) = start(&app).await?;
    let held = every_reader(&pool(&app)?).ok_or("pool was not idle")?;
    let created = tokio::time::timeout(
        Duration::from_secs(3),
        send(address, "POST", "/api/session", "{}"),
    )
    .await;
    let path = format!("/api/session/{}/fork", fixture.session);
    let forked =
        tokio::time::timeout(Duration::from_secs(3), send(address, "POST", &path, "{}")).await;
    drop(held);
    host.stop().await;
    let forked = forked.map_err(|_| "fork waited for a reader")??;
    assert!(
        forked.starts_with("HTTP/1.1 200 "),
        "fork failed with every reader held: {forked}"
    );
    let created = created.map_err(|_| "create waited for a reader")??;
    assert!(
        created.starts_with("HTTP/1.1 200 "),
        "create failed with every reader held: {created}"
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn pending_list_waits_for_a_reader_without_parking_the_runtime() -> Result<(), String> {
    let (fixture, app, _driver) = long_session("pending-reader-wait").await?;
    let (host, address) = start(&app).await?;
    let held = every_reader(&pool(&app)?).ok_or("pool was not idle")?;
    let result = assert_reader_busy(
        address,
        &format!("/api/session/{}/pending", fixture.session),
    )
    .await;
    drop(held);
    host.stop().await;
    result
}

#[tokio::test(flavor = "current_thread")]
async fn session_control_gets_return_retryable_busy_without_parking_the_runtime(
) -> Result<(), String> {
    let (fixture, app, _driver) = long_session("session-control-reader-pressure").await?;
    let directory = fixture._scratch.0.to_str().ok_or("fixture path")?;
    let session = app
        .create_session_record(
            &grapt_session::SessionSeed::new(
                app.catalog_snapshot().project.clone(),
                directory,
                "control read fixture",
            )
            .map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
    let (host, address) = start(&app).await?;
    let held = every_reader(&pool(&app)?).ok_or("pool was not idle")?;
    let paths = [
        "subagent-model",
        "preset",
        "instructions/entries",
        "instructions/inspect",
    ]
    .map(|route| format!("/api/session/{session}/{route}"));
    for path in &paths {
        assert_reader_busy(address, path).await?;
    }

    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("session", session.as_str())
        .append_pair("location[directory]", directory)
        .finish();
    for route in ["/api/mcp", "/api/form/request"] {
        let path = format!("{route}?{query}");
        let response = tokio::time::timeout(Duration::from_secs(3), get(address, &path))
            .await
            .map_err(|_| format!("{route} waited for a WAL reader"))??;
        assert!(response.starts_with("HTTP/1.1 200 "), "{route}: {response}");
    }

    drop(held);
    for path in &paths {
        let recovered = get(address, path).await?;
        assert!(
            recovered.starts_with("HTTP/1.1 200 "),
            "{path}: {recovered}"
        );
    }
    host.stop().await;
    Ok(())
}

async fn assert_reader_busy(address: SocketAddr, path: &str) -> Result<(), String> {
    let ticks = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&ticks);
    let ticker = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            counted.fetch_add(1, Ordering::Release);
        }
    });
    let (finished, done) = mpsc::sync_channel::<()>(1);
    // Sampled off the runtime for the request's whole life, so a stall is seen
    // wherever the request blocks, not only before it reaches its handler.
    let watcher = std::thread::spawn(move || {
        let (mut seen, mut quiet, mut longest) = (0, 0u32, 0u32);
        while let Err(mpsc::RecvTimeoutError::Timeout) =
            done.recv_timeout(Duration::from_millis(25))
        {
            let now = ticks.load(Ordering::Acquire);
            quiet = if now == seen { quiet + 1 } else { 0 };
            longest = longest.max(quiet);
            seen = now;
        }
        (longest, seen)
    });
    let response = tokio::time::timeout(Duration::from_secs(3), get(address, path)).await;
    let _sent = finished.send(());
    ticker.abort();
    let (longest, progressed) = watcher.join().map_err(|_| "watcher panicked")?;
    // Eight quiet samples is 200 ms, well inside the route's 500 ms reader
    // deadline, so a checkout that holds the runtime for that deadline fails.
    assert!(
        longest <= 8,
        "the read route parked the runtime for {longest} samples"
    );
    assert!(
        progressed >= 10,
        "the runtime ticked only {progressed} times while the request waited"
    );
    let response = response.map_err(|_| "the read route outlived its read deadline")??;
    assert!(
        response.starts_with("HTTP/1.1 503 "),
        "{path} did not return a retryable refusal: {response}"
    );
    assert!(response
        .lines()
        .any(|line| line.eq_ignore_ascii_case("retry-after: 1")));
    Ok(())
}

#[tokio::test]
async fn a_history_walk_holds_no_reader_while_its_consumer_runs() -> Result<(), String> {
    let (fixture, app, _driver) = long_session("history-walk-lease").await?;
    // Past one 128-row page, so the walk takes a second lease.
    for step in 31..=140 {
        text_step(&app, &fixture, step).await?;
    }
    let pool = pool(&app)?;
    let mut rows = 0usize;
    let mut leased_rows = 0usize;
    crate::dogfood::history::History::new(&app).visit_history_rows(&fixture.session, |_| {
        rows += 1;
        match every_reader(&pool) {
            Some(leases) => leases
                .into_iter()
                .try_for_each(ReadLease::finish)
                .map_err(|error| error.to_string())?,
            None => leased_rows += 1,
        }
        Ok(())
    })?;
    assert!(rows > 128, "the walk stayed on one page: {rows} rows");
    assert_eq!(leased_rows, 0, "a reader stayed leased across the walk");
    Ok(())
}
