//! A loopback Streamable-HTTP MCP endpoint the resume tests serve their
//! scripted StateEngine through. Each POST carries one JSON-RPC message, as a
//! remote declaration sends it; requests are answered one at a time, in order.
use crate::application::session_config::tests::ingress::peer_request;
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

/// What the scripted server does with one request.
pub(super) enum Reply {
    /// A complete JSON-RPC frame.
    Frame(Value),
    /// Accepted with no body, as for a notification.
    Silent,
    /// Drop the connection without an answer.
    Close,
}

pub(super) type Respond<'a> = Pin<Box<dyn Future<Output = Result<Reply, String>> + Send + 'a>>;

/// A scripted server: one answer per request.
pub(super) trait Script: Send + 'static {
    fn respond<'a>(&'a mut self, request: &'a Value) -> Respond<'a>;
}

pub(super) struct WirePeer {
    pub(super) url: String,
    task: tokio::task::JoinHandle<Result<(), String>>,
}

impl Drop for WirePeer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl WirePeer {
    /// Stop serving at once; a script still waiting on a request reports its
    /// cancellation.
    pub(super) async fn abort(mut self) -> Result<Result<(), String>, tokio::task::JoinError> {
        self.task.abort();
        (&mut self.task).await
    }

    /// Stop serving and report whether the script stayed within its bound.
    pub(super) async fn finish(mut self) -> Result<(), String> {
        let task = &mut self.task;
        match tokio::time::timeout(Duration::from_millis(200), task).await {
            Ok(joined) => joined.map_err(|error| error.to_string())?,
            // Still waiting for a request: the script never failed.
            Err(_) => Ok(()),
        }
    }
}

/// Serve `script` on a fresh loopback port for at most `bound` POSTs.
pub(super) async fn serve(
    mut script: impl Script,
    bound: usize,
) -> Result<WirePeer, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    let task = tokio::spawn(async move {
        let mut posts = 0;
        loop {
            let (mut stream, _) = listener.accept().await.map_err(|error| error.to_string())?;
            let Ok((get, request)) = peer_request(&mut stream).await else {
                continue;
            };
            if get {
                // No server-initiated stream: the client reads replies inline.
                let head = "HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
                stream
                    .write_all(head.as_bytes())
                    .await
                    .map_err(|error| error.to_string())?;
                continue;
            }
            posts += 1;
            if posts > bound {
                return Err("fixture request bound reached".into());
            }
            let head = match script.respond(&request).await? {
                Reply::Frame(frame) => {
                    let body = frame.to_string();
                    format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
                }
                Reply::Silent => {
                    "HTTP/1.1 202 Accepted\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".into()
                }
                Reply::Close => continue,
            };
            stream
                .write_all(head.as_bytes())
                .await
                .map_err(|error| error.to_string())?;
        }
    });
    Ok(WirePeer { url, task })
}

/// A remote declaration for the endpoint `peer` serves.
pub(super) fn declaration(peer: &WirePeer) -> grapt_extensions::mcp::Declaration {
    grapt_extensions::mcp::Declaration::Remote {
        url: peer.url.clone(),
        headers: std::collections::BTreeMap::new(),
        oauth: false,
        timeouts: grapt_extensions::mcp::McpTimeouts::default(),
    }
}
