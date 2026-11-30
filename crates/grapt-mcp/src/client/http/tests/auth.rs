use super::*;
use crate::client::http::auth::{BearerFuture, BearerLease, BearerProvider};
use grapt_types::Secret;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

type LeaseStep = Option<(&'static str, &'static str, u64)>;

struct Sequence {
    steps: Mutex<VecDeque<LeaseStep>>,
    rejected: Mutex<Vec<Option<u64>>>,
}
impl Sequence {
    fn new(steps: Vec<LeaseStep>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            rejected: Mutex::new(Vec::new()),
        })
    }
}
impl BearerProvider for Sequence {
    fn acquire(&self, rejected: Option<u64>) -> BearerFuture<'_> {
        Box::pin(async move {
            self.rejected
                .lock()
                .map_err(|_| HttpError::State)?
                .push(rejected);
            self.steps
                .lock()
                .map_err(|_| HttpError::State)?
                .pop_front()
                .ok_or(HttpError::State)?
                .map(|(generation, token, revision)| {
                    Ok(BearerLease {
                        generation: generation.parse().map_err(|_| HttpError::State)?,
                        token: Secret::new(token.to_owned()),
                        revision,
                    })
                })
                .transpose()
        })
    }
}
const CALL:&[u8]=br#"{"jsonrpc":"2.0","id":17,"method":"tools/call","params":{"name":"echo","arguments":{"text":"once"}}}"#;
#[tokio::test]
async fn explicit_401_refreshes_once_with_same_generation_and_exact_request() -> TestResult {
    let (endpoint, task) = fixture(vec![
        response("401 Unauthorized", "", ""),
        response(
            "200 OK",
            "Content-Type: application/json\r\n",
            r#"{"jsonrpc":"2.0","id":17,"result":{}}"#,
        ),
    ])
    .await?;
    let provider = Sequence::new(vec![
        Some(("mcl_first", "expired", 1)),
        Some(("mcl_first", "rotated", 2)),
    ]);
    let client = HttpClient::new(&endpoint, 4096)?.with_bearer(provider.clone())?;
    let _ = client.post(CALL, BUDGET).await?;
    let requests = task.await?.map_err(|e| e.to_string())?;
    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains("authorization: Bearer expired\r\n"));
    assert!(requests[1].contains("authorization: Bearer rotated\r\n"));
    assert_eq!(
        requests[0].split_once("\r\n\r\n").map(|v| v.1),
        requests[1].split_once("\r\n\r\n").map(|v| v.1)
    );
    assert_eq!(
        *provider.rejected.lock().map_err(|_| "fixture lock")?,
        vec![None, Some(1)]
    );
    Ok(())
}
#[tokio::test]
async fn a_new_login_cannot_replay_a_call_approved_for_the_old_account() -> TestResult {
    let (endpoint, task) = fixture(vec![response("401 Unauthorized", "", "")]).await?;
    let provider = Sequence::new(vec![
        Some(("mcl_first", "first", 1)),
        Some(("mcl_second", "second", 2)),
    ]);
    let client = HttpClient::new(&endpoint, 4096)?.with_bearer(provider)?;
    assert!(matches!(
        client.post(CALL, BUDGET).await,
        Err(HttpError::Authentication)
    ));
    assert_eq!(task.await?.map_err(|e| e.to_string())?.len(), 1);
    Ok(())
}
#[tokio::test]
async fn anonymous_sessions_cannot_silently_acquire_a_new_login() -> TestResult {
    let (endpoint, task) = fixture(vec![response("202 Accepted", "", "")]).await?;
    let provider = Sequence::new(vec![None, Some(("mcl_new", "new-account", 1))]);
    let client = HttpClient::new(&endpoint, 4096)?.with_bearer(provider)?;
    let notification = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    assert!(matches!(
        client.post(notification, BUDGET).await?,
        HttpReply::Accepted
    ));
    assert!(matches!(
        client.post(CALL, BUDGET).await,
        Err(HttpError::Authentication)
    ));
    assert_eq!(task.await?.map_err(|e| e.to_string())?.len(), 1);
    Ok(())
}
#[tokio::test]
async fn an_ambiguous_network_failure_never_authorizes_refresh_or_replay() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/mcp", listener.local_addr()?);
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        request(&mut stream).await
    });
    let provider = Sequence::new(vec![Some(("mcl_first", "first", 1))]);
    let client = HttpClient::new(&endpoint, 4096)?.with_bearer(provider.clone())?;
    assert!(matches!(
        client.post(CALL, BUDGET).await,
        Err(HttpError::Transport)
    ));
    assert!(task
        .await?
        .map_err(|e| e.to_string())?
        .ends_with(std::str::from_utf8(CALL)?));
    assert_eq!(
        provider.rejected.lock().map_err(|_| "fixture lock")?.len(),
        1
    );
    Ok(())
}
#[tokio::test]
async fn token_acquisition_is_inside_the_original_request_deadline() -> TestResult {
    struct Waiting;
    impl BearerProvider for Waiting {
        fn acquire(&self, _: Option<u64>) -> BearerFuture<'_> {
            Box::pin(async { std::future::pending().await })
        }
    }
    let client = HttpClient::new("http://127.0.0.1:1/mcp", 4096)?.with_bearer(Arc::new(Waiting))?;
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(1),
            client.post(CALL, Duration::from_millis(20))
        )
        .await?,
        Err(HttpError::TimedOut)
    ));
    Ok(())
}

#[tokio::test]
async fn credential_read_refusal_leaves_the_authenticated_channel_reusable() -> TestResult {
    use crate::host::channel::{ChannelError, McpChannel};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Contended {
        reads: AtomicUsize,
        ready: Arc<Sequence>,
    }
    impl BearerProvider for Contended {
        fn acquire(&self, rejected: Option<u64>) -> BearerFuture<'_> {
            if self.reads.fetch_add(1, Ordering::Relaxed) == 1 {
                Box::pin(async { Err(HttpError::CredentialStorageUnavailable) })
            } else {
                self.ready.acquire(rejected)
            }
        }
    }

    let (endpoint, server) = fixture(vec![
        response(
            "200 OK",
            "Content-Type: application/json\r\n",
            r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#,
        ),
        response(
            "200 OK",
            "Content-Type: application/json\r\n",
            r#"{"jsonrpc":"2.0","id":3,"result":{"tools":[]}}"#,
        ),
    ])
    .await?;
    let provider = Arc::new(Contended {
        reads: AtomicUsize::new(0),
        ready: Sequence::new(vec![Some(("mcl_fixture", "fixture-access", 1)); 2]),
    });
    let client = HttpClient::new(&endpoint, 4096)?.with_bearer(provider)?;
    let connection = crate::client::connect(client, budgets())?;
    let bounds = crate::McpBounds::conservative()?;
    let mut channel = McpChannel::new(connection.reader, connection.writer, bounds);

    let first = crate::tools_list_request(channel.sequence(), bounds)?;
    assert!(channel.exchange(first, BUDGET).await.is_ok());
    let refused = crate::tools_list_request(channel.sequence(), bounds)?;
    assert!(matches!(
        channel.exchange(refused, BUDGET).await,
        Err(ChannelError::CredentialStorageUnavailable)
    ));
    let next = crate::tools_list_request(channel.sequence(), bounds)?;
    assert!(channel.exchange(next, BUDGET).await.is_ok());

    let requests = tokio::time::timeout(BUDGET, server)
        .await??
        .map_err(|e| e.to_string())?;
    assert_eq!(requests.len(), 2);
    Ok(())
}

#[tokio::test]
async fn notification_resumes_refresh_without_resending_a_rejected_credential() -> TestResult {
    #[derive(Default)]
    struct ContendedRefresh(Mutex<Vec<Option<u64>>>);

    impl BearerProvider for ContendedRefresh {
        fn acquire(&self, rejected: Option<u64>) -> BearerFuture<'_> {
            Box::pin(async move {
                let mut reads = self.0.lock().map_err(|_| HttpError::State)?;
                reads.push(rejected);
                if reads.len() == 2 {
                    return Err(HttpError::CredentialStorageUnavailable);
                }
                let (token, revision) = match rejected {
                    Some(1) => ("fixture-rotated", 2),
                    None => ("fixture-rejected", 1),
                    _ => return Err(HttpError::State),
                };
                Ok(Some(BearerLease {
                    token: Secret::new(token.to_owned()),
                    generation: "mcl_fixture".parse().map_err(|_| HttpError::State)?,
                    revision,
                }))
            })
        }
    }

    let (endpoint, server) = fixture(vec![
        response("401 Unauthorized", "", ""),
        response("202 Accepted", "", ""),
    ])
    .await?;
    let provider = Arc::new(ContendedRefresh::default());
    let client = HttpClient::new(&endpoint, 4096)?.with_bearer(provider.clone())?;
    let mut connection = crate::client::connect(client, budgets())?;
    connection
        .writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/roots/list_changed\"}\n")
        .await?;

    let requests = tokio::time::timeout(BUDGET, server)
        .await??
        .map_err(|error| error.to_string())?;
    assert!(requests[0].contains("authorization: Bearer fixture-rejected\r\n"));
    assert!(requests[1].contains("authorization: Bearer fixture-rotated\r\n"));
    assert_eq!(
        *provider.0.lock().map_err(|_| "fixture lock")?,
        [None, Some(1), Some(1)]
    );
    Ok(())
}

#[tokio::test]
async fn notification_refresh_contention_keeps_foreground_calls_alive() -> TestResult {
    use crate::host::channel::McpChannel;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct BlockedRefresh {
        reads: AtomicUsize,
        refresh_started: Notify,
        refresh_retried: Notify,
    }
    impl BearerProvider for BlockedRefresh {
        fn acquire(&self, rejected: Option<u64>) -> BearerFuture<'_> {
            Box::pin(async move {
                if let Some(rejected) = rejected {
                    assert_eq!(rejected, 1);
                    let read = self.reads.fetch_add(1, Ordering::Relaxed);
                    if read == 0 {
                        self.refresh_started.notify_one();
                    }
                    if read == 2 {
                        self.refresh_retried.notify_one();
                    }
                    return Err(HttpError::CredentialStorageUnavailable);
                }
                Ok(Some(BearerLease {
                    token: Secret::new("fixture-access".into()),
                    generation: "mcl_fixture".parse().map_err(|_| HttpError::State)?,
                    revision: 1,
                }))
            })
        }
    }

    let (endpoint, server) = fixture(vec![
        response("202 Accepted", "", ""),
        response("401 Unauthorized", "", ""),
        response(
            "200 OK",
            "Content-Type: application/json\r\n",
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
        ),
    ])
    .await?;
    let provider = Arc::new(BlockedRefresh::default());
    let client = HttpClient::new(&endpoint, 4096)?.with_bearer(provider.clone())?;
    let mut transport_budgets = budgets();
    transport_budgets.catalog = Duration::from_millis(400);
    let connection = crate::client::connect(client, transport_budgets)?;
    let bounds = crate::McpBounds::conservative()?;
    let mut channel = McpChannel::new(connection.reader, connection.writer, bounds);
    channel
        .notify(crate::initialized_notification(bounds)?, BUDGET)
        .await
        .map_err(|error| format!("notification could not be queued: {error:?}"))?;
    tokio::time::timeout(BUDGET, provider.refresh_started.notified()).await?;
    // Give the already-started notification GET its entire catalog budget.
    tokio::time::sleep(transport_budgets.catalog).await;

    let tool = crate::McpToolName::new("echo").ok_or("fixture tool name")?;
    let request =
        crate::tools_call_request(channel.sequence(), bounds, &tool, serde_json::json!({}))?;
    channel
        .exchange(request, BUDGET)
        .await
        .map_err(|error| format!("foreground channel lost during refresh: {error:?}"))?;
    tokio::time::timeout(BUDGET, provider.refresh_retried.notified()).await?;
    let requests = tokio::time::timeout(BUDGET, server)
        .await??
        .map_err(|error| error.to_string())?;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("GET "))
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn pending_notification_credential_read_keeps_foreground_calls_alive() -> TestResult {
    use crate::host::channel::McpChannel;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;

    struct PendingRead {
        reads: AtomicUsize,
        blocked: Mutex<Option<oneshot::Receiver<()>>>,
        ready: Arc<Sequence>,
    }
    impl BearerProvider for PendingRead {
        fn acquire(&self, rejected: Option<u64>) -> BearerFuture<'_> {
            Box::pin(async move {
                if self.reads.fetch_add(1, Ordering::Relaxed) == 1 {
                    let blocked = self.blocked.lock().map_err(|_| HttpError::State)?.take();
                    blocked
                        .ok_or(HttpError::State)?
                        .await
                        .map_err(|_| HttpError::State)?;
                }
                self.ready.acquire(rejected).await
            })
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/mcp", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        assert!(request(&mut stream)
            .await?
            .contains("notifications/initialized"));
        stream
            .write_all(response("202 Accepted", "", "").as_bytes())
            .await?;
        let mut gets = 0;
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await?;
            let reply = if request(&mut stream).await?.starts_with("GET ") {
                gets += 1;
                response("405 Method Not Allowed", "", "")
            } else {
                response(
                    "200 OK",
                    "Content-Type: application/json\r\n",
                    r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
                )
            };
            stream.write_all(reply.as_bytes()).await?;
        }
        Ok::<_, FixtureError>(gets)
    });
    let (mut blocked, read) = oneshot::channel();
    let provider = Arc::new(PendingRead {
        reads: AtomicUsize::new(0),
        blocked: Mutex::new(Some(read)),
        ready: Sequence::new(vec![Some(("mcl_fixture", "fixture-access", 1)); 3]),
    });
    let client = HttpClient::new(&endpoint, 4096)?.with_bearer(provider.clone())?;
    let connection = crate::client::connect(
        client,
        crate::client::TransportBudgets {
            catalog: Duration::from_secs(1),
            ..budgets()
        },
    )?;
    let bounds = crate::McpBounds::conservative()?;
    let mut channel = McpChannel::new(connection.reader, connection.writer, bounds);
    channel
        .notify(crate::initialized_notification(bounds)?, BUDGET)
        .await
        .map_err(|error| format!("notification could not be queued: {error:?}"))?;
    // The provider stays alive, so closure witnesses cancellation of the pending read.
    tokio::time::timeout(BUDGET, blocked.closed()).await?;

    let tool = crate::McpToolName::new("echo").ok_or("fixture tool name")?;
    let call = crate::tools_call_request(channel.sequence(), bounds, &tool, serde_json::json!({}))?;
    channel
        .exchange(call, BUDGET)
        .await
        .map_err(|error| format!("foreground channel lost after credential deadline: {error:?}"))?;
    assert_eq!(
        tokio::time::timeout(BUDGET, server)
            .await??
            .map_err(|e| e.to_string())?,
        1
    );
    Ok(())
}
