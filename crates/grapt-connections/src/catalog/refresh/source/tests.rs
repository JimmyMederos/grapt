use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Answer one request with `reply`, returning the request head it read.
async fn serve(
    reply: Vec<u8>,
) -> std::io::Result<(u16, tokio::task::JoinHandle<std::io::Result<String>>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut head = Vec::new();
        let mut chunk = [0; 1024];
        while !head.ends_with(b"\r\n\r\n") {
            let count = socket.read(&mut chunk).await?;
            if count == 0 {
                break;
            }
            head.extend_from_slice(&chunk[..count]);
        }
        socket.write_all(&reply).await?;
        Ok(String::from_utf8_lossy(&head).to_ascii_lowercase())
    });
    Ok((port, server))
}

#[tokio::test]
async fn a_new_catalog_arrives_with_its_validator() -> TestResult {
    let body = r#"{"p":{"id":"p","models":{}}}"#;
    let reply = format!(
        "HTTP/1.1 200 OK\r\nETag: \"v2\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let (port, server) = serve(reply.into_bytes()).await?;
    let answer = Source::loopback(port, 1024)?.fetch(None).await?;
    let expected = Answer::Body {
        bytes: body.as_bytes().to_vec(),
        etag: Some("\"v2\"".into()),
    };
    assert_eq!(answer, expected);
    assert!(!server.await??.contains("if-none-match"));
    Ok(())
}

#[tokio::test]
async fn an_unchanged_catalog_is_confirmed_by_its_validator() -> TestResult {
    let reply = b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_vec();
    let (port, server) = serve(reply).await?;
    let answer = Source::loopback(port, 1024)?.fetch(Some("\"v1\"")).await?;
    assert_eq!(answer, Answer::Unchanged);
    assert!(server.await??.contains("if-none-match: \"v1\""));
    Ok(())
}

#[tokio::test]
async fn a_catalog_past_its_byte_bound_is_refused() -> TestResult {
    let body = "x".repeat(2048);
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let (port, server) = serve(reply.into_bytes()).await?;
    let answer = Source::loopback(port, 1024)?.fetch(None).await;
    assert_eq!(
        answer,
        Err(crate::catalog::CatalogError::Fetch(
            "models.dev catalog exceeds its byte bound".to_owned()
        ))
    );
    server.abort();
    Ok(())
}
