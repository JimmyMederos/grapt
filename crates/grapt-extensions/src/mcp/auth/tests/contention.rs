use super::*;
use grapt_store::{
    read_pool::{ReadPool, ReadPoolError, READ_CAPACITY},
    EventStore,
};
use std::future::Future;
use std::time::Duration;

const SERVER: &str = "docs";
const LOGIN: &str = "mcl_active";
const RESOURCE: &str = "https://mcp.invalid/mcp";

fn file_backed(
    profile: &Profile,
    resource: &str,
) -> Result<(Arc<AuthManager>, ReadPool), Box<dyn std::error::Error>> {
    let mut store = EventStore::open(
        &profile.0.join("credentials.sqlite"),
        env!("CARGO_PKG_VERSION"),
    )?;
    store.replace_mcp_credential(
        &AuthManager::key(SERVER, resource)?,
        McpCredentialRevision::Missing,
        Some(credential(resource, LOGIN)?.encode()?),
    )?;
    let pool = store.read_pool()?.ok_or("file store has no read pool")?;
    let gateway = grapt_session::inbox::InboxGatewayOwner::start(
        store,
        grapt_store::gateway::GatewayConfig::default(),
    )?
    .handle();
    let manager = AuthManager::new(&profile.0, gateway, Arc::new(Clock))?;
    Ok((manager, pool))
}

async fn with_full_pool<T>(
    pool: ReadPool,
    work: impl Future<Output = T>,
) -> Result<T, Box<dyn std::error::Error>> {
    let (ready, acquired) = tokio::sync::oneshot::channel();
    let (release, done) = tokio::sync::oneshot::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || -> Result<(), ReadPoolError> {
        let leases = (0..READ_CAPACITY)
            .map(|_| pool.checkout())
            .collect::<Result<Vec<_>, _>>()?;
        let _ = ready.send(());
        let _ = done.blocking_recv();
        for lease in leases {
            lease.finish()?;
        }
        Ok(())
    });
    let result = match acquired.await {
        Ok(()) => Some(work.await),
        Err(_) => None,
    };
    drop(release);
    holder.await??;
    result.ok_or_else(|| "WAL reader fixture never acquired its leases".into())
}

#[tokio::test]
async fn logout_commits_a_tombstone_with_every_wal_reader_lent_out() -> TestResult {
    let profile = Profile::new()?;
    let (manager, pool) = file_backed(&profile, RESOURCE)?;
    let snapshot = with_full_pool(pool, async {
        manager.logout(SERVER, RESOURCE).await?;
        let reopened = EventStore::open(
            &profile.0.join("credentials.sqlite"),
            env!("CARGO_PKG_VERSION"),
        )?;
        Ok::<_, Box<dyn std::error::Error>>(
            reopened.mcp_credential(&AuthManager::key(SERVER, RESOURCE)?)?,
        )
    })
    .await??;
    assert_eq!(snapshot.revision, McpCredentialRevision::Stored(2));
    assert!(snapshot.value.is_none());
    Ok(())
}

#[tokio::test]
async fn credential_lookup_with_every_wal_reader_lent_out_refuses_before_dispatch() -> TestResult {
    let profile = Profile::new()?;
    let (manager, pool) = file_backed(&profile, RESOURCE)?;
    let bearer = manager.bearer(SERVER, RESOURCE);
    let result = with_full_pool(pool, bearer.acquire(None)).await?;
    let error = result.err().ok_or("storage contention was ignored")?;
    assert_eq!(
        error.to_string(),
        "MCP credential storage is unavailable; retry the request"
    );
    let active = bearer
        .acquire(None)
        .await?
        .ok_or("contention cleared the active credential")?;
    assert_eq!(active.generation.as_str(), LOGIN);
    assert_eq!(active.revision, 1);
    Ok(())
}

type NotificationServer =
    tokio::task::JoinHandle<Result<(), Box<dyn std::error::Error + Send + Sync>>>;

async fn notification_refresh_server(
) -> Result<(String, NotificationServer), Box<dyn std::error::Error>> {
    use crate::mcp::tests::fixtures::{http_request, http_response};
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/mcp", listener.local_addr()?);
    let server = tokio::spawn(async move {
        for (expected, reply) in [
            (
                "notifications/initialized",
                http_response("202 Accepted", "", ""),
            ),
            ("GET ", http_response("401 Unauthorized", "", "")),
            (
                "tools/call",
                http_response(
                    "200 OK",
                    "Content-Type: application/json\r\n",
                    r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
                ),
            ),
            ("GET ", http_response("405 Method Not Allowed", "", "")),
        ] {
            let (mut stream, _) = listener.accept().await?;
            assert!(http_request(&mut stream).await?.contains(expected));
            stream.write_all(reply.as_bytes()).await?;
        }
        Ok(())
    });
    Ok((endpoint, server))
}

#[tokio::test]
async fn notification_deadlines_share_one_refresh_slot() -> TestResult {
    use grapt_mcp::client::{
        connect, BearerFuture, BearerProvider, HttpClient, HttpError, TransportBudgets,
    };
    use grapt_mcp::host::channel::McpChannel;
    use tokio::sync::mpsc;

    struct ObservedBearer {
        inner: Arc<dyn BearerProvider>,
        refreshes: mpsc::Sender<u64>,
    }
    impl BearerProvider for ObservedBearer {
        fn acquire(&self, rejected: Option<u64>) -> BearerFuture<'_> {
            Box::pin(async move {
                if let Some(revision) = rejected {
                    self.refreshes
                        .try_send(revision)
                        .map_err(|_| HttpError::State)?;
                }
                self.inner.acquire(rejected).await
            })
        }
    }

    let (endpoint, server) = notification_refresh_server().await?;
    let profile = Profile::new()?;
    let (manager, _) = file_backed(&profile, RESOURCE)?;
    let reserved = manager.operations.try_acquire_many(6)?;
    let budget = Duration::from_secs(5);
    let held = manager.lock.acquire(budget).await?;
    let (refreshes, mut attempts) = mpsc::channel(4);
    let client = HttpClient::new(&endpoint, 4096)?.with_bearer(Arc::new(ObservedBearer {
        inner: manager.bearer(SERVER, RESOURCE),
        refreshes,
    }))?;
    let connection = connect(
        client,
        TransportBudgets {
            startup: budget,
            catalog: Duration::from_millis(400),
            execution: budget,
        },
    )?;
    let bounds = grapt_mcp::McpBounds::conservative()?;
    let mut channel = McpChannel::new(connection.reader, connection.writer, bounds);
    channel
        .notify(grapt_mcp::initialized_notification(bounds)?, budget)
        .await
        .map_err(|error| format!("could not initialize fixture: {error:?}"))?;
    // The third attempt witnesses two elapsed GET deadlines while the refresh is locked out.
    for _ in 0..3 {
        assert_eq!(
            tokio::time::timeout(budget, attempts.recv()).await?,
            Some(1)
        );
    }
    assert_eq!(
        manager.operations.available_permits(),
        1,
        "GET retries consumed the spare auth slot"
    );
    let tool = grapt_mcp::McpToolName::new("echo").ok_or("fixture tool name")?;
    let call =
        grapt_mcp::tools_call_request(channel.sequence(), bounds, &tool, serde_json::json!({}))?;
    channel
        .exchange(call, budget)
        .await
        .map_err(|error| format!("foreground MCP call failed: {error:?}"))?;
    // Advance the stored revision so the detached refresh can settle without network I/O.
    manager
        .write(
            &AuthManager::key(SERVER, RESOURCE)?,
            McpCredentialRevision::Stored(1),
            Some(credential(RESOURCE, LOGIN)?.encode()?),
        )
        .await?;
    drop(held);
    tokio::time::timeout(budget, server)
        .await??
        .map_err(|error| error.to_string())?;
    drop(connection.task);
    let settled = tokio::time::timeout(budget, manager.operations.acquire_many(2)).await??;
    drop(settled);
    drop(reserved);
    assert_eq!(manager.operations.available_permits(), 8);
    Ok(())
}
