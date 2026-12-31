use super::ApiClient;
use crate::client::ClientEndpoint;
use crate::CliLimits;
use grapt_types::SessionId;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn seat01_event_observation_is_not_approval_and_opt_in_is_session_scoped(
) -> Result<(), Box<dyn std::error::Error>> {
    let selected = "ses_approval_wire".parse::<SessionId>()?;
    // A prompt's approver stream also names the Session's window.
    for (scope, window) in [
        (None, false),
        (Some(selected.clone()), false),
        (Some(selected), true),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint =
            ClientEndpoint::attributed_loopback(&format!("http://{}/", listener.local_addr()?))?;
        let client = ApiClient::loopback_within(
            endpoint,
            Some(("test", "test")),
            CliLimits::production(),
            Duration::from_secs(2),
            Duration::from_secs(2),
        )?;
        let peer = async {
            let (mut stream, _) = listener.accept().await?;
            let mut bytes = Vec::new();
            for _ in 0..16 {
                let mut chunk = [0_u8; 1024];
                let count = stream.read(&mut chunk).await?;
                if count == 0 {
                    return Err("incomplete event request".into());
                }
                bytes.extend_from_slice(&chunk[..count]);
                if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
                    return Ok::<_, Box<dyn std::error::Error>>(String::from_utf8(bytes)?);
                }
            }
            Err("over-bound event request".into())
        };
        let subscribe = async {
            match scope.as_ref().filter(|_| window) {
                Some(session) => client.prompt_events(session, "msg_prompt_wire").await,
                None => client.events_with_approver(scope.as_ref()).await,
            }
        };
        let (subscription, wire) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(subscribe, peer)
        })
        .await?;
        drop(subscription?);
        let wire = wire?.to_ascii_lowercase();
        let query = if window {
            "?session=ses_approval_wire"
        } else {
            ""
        };
        assert!(wire.starts_with(&format!("get /api/event{query} http/1.1\r\n")));
        assert!(
            wire.contains("authorization: basic "),
            "approver attachment bypassed ordinary authentication"
        );
        match scope {
            Some(session) => {
                assert!(
                    wire.contains(&format!("x-grapt-approver: {}\r\n", session.as_str())),
                    "attachment did not name its selected Session"
                );
                if window {
                    assert!(
                        wire.contains("x-grapt-approver-input: msg_prompt_wire\r\n"),
                        "prompt approver stream did not scope its input identity"
                    );
                    assert!(
                        wire.contains("x-grapt-approver-questions: wait\r\n"),
                        "a prompt that ends with its turn left questions open after it"
                    );
                } else {
                    assert!(
                        !wire.contains("x-grapt-approver-questions:"),
                        "a session-wide approver unexpectedly kept questions within the turn"
                    );
                    assert!(
                        !wire.contains("x-grapt-approver-input:"),
                        "session-wide approver unexpectedly carried an input scope"
                    );
                }
            }
            None => assert!(
                !wire.contains("x-grapt-approver:"),
                "ordinary headless observer became an approver"
            ),
        }
    }
    Ok(())
}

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
        Some(Err(crate::ApiClientError::Transport(failure))) => {
            assert!(failure.is_timeout(), "{failure}");
            Ok(())
        }
        other => Err(format!("the silent stream did not time out: {other:?}").into()),
    }
}

#[tokio::test]
async fn truncated_chunked_sse_keeps_the_cli_transport_source_chain(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_client::{
        http::{ResponseFramingError, TransportFailure},
        transport::TransportError,
    };
    use std::error::Error;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let root = format!("http://{}/", listener.local_addr()?);
    let endpoint = ClientEndpoint::attributed_loopback(&root)?;
    let client = ApiClient::loopback_within(
        endpoint,
        None,
        CliLimits::production(),
        Duration::from_secs(2),
        Duration::from_secs(2),
    )?;
    let peer = async {
        let (mut socket, _) = listener.accept().await?;
        let mut request = Vec::new();
        for _ in 0..16 {
            let mut bytes = [0; 1024];
            let count = socket.read(&mut bytes).await?;
            if count == 0 {
                break;
            }
            request.extend_from_slice(&bytes[..count]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                assert!(request.starts_with(b"GET /api/event HTTP/1.1\r\n"));
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n: ping\n\n\r\n").await?;
                return Ok::<_, Box<dyn Error>>(());
            }
        }
        Err("incomplete SSE subscription request".into())
    };
    let ((), outcome) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::try_join!(peer, async {
            Ok::<_, Box<dyn Error>>(client.events().await?.next().await)
        })
    })
    .await??;
    let Err(error) = outcome else {
        panic!("an unterminated chunked stream must fail");
    };
    assert_eq!(
        error.to_string(),
        format!("request transport failed before a complete response: GET {root}api/event: no reply after the request was sent: the reply ended before its declared body")
    );
    let framing = error
        .source()
        .and_then(|source| source.downcast_ref::<TransportFailure>())
        .and_then(Error::source)
        .and_then(|source| source.downcast_ref::<TransportError>())
        .and_then(Error::source)
        .and_then(|source| source.downcast_ref::<ResponseFramingError>());
    assert_eq!(framing, Some(&ResponseFramingError::TruncatedBody));
    Ok(())
}
