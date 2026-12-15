use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const CATALOG: &str = r#"{"p":{"id":"p","models":{"m":{"id":"m"}}}}"#;

fn owner(root: &Path) -> Result<Arc<ConnectionSetup>, Box<dyn std::error::Error>> {
    crate::connection_setup::first_use::initialize_empty_profile(root)?;
    let limits = crate::providers::limits::ProductionProviderLimits {
        connect: std::time::Duration::from_secs(5),
        response_head: std::time::Duration::from_secs(5),
        active_attempts: std::num::NonZeroUsize::new(1).ok_or("zero limit")?,
        child_attempts: std::num::NonZeroUsize::new(1).ok_or("zero limit")?,
    };
    let (owner, _driver) =
        ConnectionSetup::administration(root, crate::application::event_hub()?, limits, false);
    Ok(owner)
}

/// Answer each request in turn with the next of `replies`.
async fn source(replies: Vec<String>) -> std::io::Result<Source> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        for reply in replies {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut head = Vec::new();
            let mut chunk = [0; 1024];
            while !head.ends_with(b"\r\n\r\n") {
                match socket.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => head.extend_from_slice(&chunk[..count]),
                }
            }
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    Source::loopback(port, 1024 * 1024).map_err(std::io::Error::other)
}

fn ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

const UNCHANGED: &str = "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n";

fn temp(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "grapt-catalog-refresh-{name}-{}",
        std::process::id()
    ))
}

#[tokio::test]
async fn a_new_catalog_replaces_the_cache_and_a_stale_one_is_confirmed() -> TestResult {
    let root = temp("replace");
    let _ = std::fs::remove_dir_all(&root);
    let owner = owner(&root)?;
    let first = source(vec![ok(CATALOG)]).await?;
    let refreshed = owner.refresh_catalog(&first).await?;
    // No service generation exists to republish in this owner.
    assert_eq!(refreshed, Refreshed::Replaced { republished: false });
    let cached = Cached::read(&root)?.ok_or("cache absent")?;
    assert_eq!(cached.etag(), Some("\"v1\""));
    // Within the hour nothing is asked; the source here has no listener left.
    assert_eq!(owner.refresh_catalog(&first).await?, Refreshed::Current);
    cached.confirmed(0).write(&root)?;
    let second = source(vec![UNCHANGED.into()]).await?;
    assert_eq!(owner.refresh_catalog(&second).await?, Refreshed::Confirmed);
    assert!(Cached::read(&root)?.ok_or("cache absent")?.fetched_ms() > 0);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[tokio::test]
async fn an_unchanged_answer_without_a_cache_is_refused() -> TestResult {
    let root = temp("unconfirmed");
    let _ = std::fs::remove_dir_all(&root);
    let owner = owner(&root)?;
    let unchanged = source(vec![UNCHANGED.into()]).await?;
    let refused = owner.refresh_catalog(&unchanged).await;
    assert!(refused.is_err_and(|reason| reason.to_string().contains("does not have")));
    assert_eq!(Cached::read(&root)?, None);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}
