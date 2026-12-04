use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::client::{ApiClient, ClientEndpoint};
use crate::{ApiClientError, CliLimits};

/// A run loop abandons its event read on every poll tick. A stream that
/// stays silent must still end once the idle allowance passes.
#[tokio::test]
async fn a_silent_stream_ends_though_each_read_is_abandoned_early(
) -> Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint =
        ClientEndpoint::attributed_loopback(&format!("http://{}/", listener.local_addr()?))?;
    let idle = Duration::from_millis(300);
    let client = ApiClient::loopback_within(
        endpoint,
        None,
        CliLimits::production(),
        Duration::from_secs(2),
        idle,
    )?;
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let mut request = [0_u8; 4096];
        let _ = stream.read(&mut request).await?;
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await?;
        // Hold the socket open and say nothing more.
        let _ = stream.read(&mut request).await?;
        Ok::<_, std::io::Error>(())
    });
    let mut events = client.events_with_approver(None).await?;
    // Ten times the idle allowance, in reads abandoned well before it.
    let mut ended = None;
    for _ in 0..60 {
        if let Ok(result) = tokio::time::timeout(Duration::from_millis(50), events.next()).await {
            ended = Some(result);
            break;
        }
    }
    drop(events);
    peer.abort();
    match ended {
        Some(Err(ApiClientError::Transport(failure))) => {
            assert!(failure.is_timeout(), "{failure}");
            Ok(())
        }
        other => Err(format!("the silent stream did not time out: {other:?}").into()),
    }
}
