//! An HTTP/1.1 provider on a real loopback socket, shared by runtime and app tests.
use std::{collections::VecDeque, io, sync::mpsc, time::Duration};

use http_body_util::{channel::Channel, BodyExt};
use hyper::{
    body::{Bytes, Frame, Incoming},
    http::request::Parts,
    server::conn::http1,
    service::service_fn,
    Request, Response,
};
use hyper_util::rt::TokioIo;
use serde_json::Value;

#[derive(Clone, serde::Deserialize)]
pub(crate) struct WireReply {
    pub status: u16,
    pub body: String,
    pub retry_after: Option<String>,
    pub disconnect_delay_ms: Option<u64>,
}

pub(crate) struct Endpoint {
    pub base: String,
    pub requests: mpsc::Receiver<(Parts, Value)>,
    worker: tokio::task::JoinHandle<()>,
}

impl Endpoint {
    pub(crate) async fn bind(
        script: impl IntoIterator<Item = WireReply>,
        exhausted: WireReply,
    ) -> io::Result<Self> {
        let mut script: VecDeque<_> = script.into_iter().collect();
        let (seen, requests) = mpsc::sync_channel(20);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let worker = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let reply = script.pop_front().unwrap_or_else(|| exhausted.clone());
                let service = service_fn(|request: Request<Incoming>| {
                    let (seen, reply) = (&seen, reply.clone());
                    async move {
                        let (head, body) = request.into_parts();
                        let payload = body.collect().await.map_err(io::Error::other)?;
                        let json = serde_json::from_slice(&payload.to_bytes())
                            .map_err(io::Error::other)?;
                        let _ = seen.try_send((head, json));
                        respond(reply).map_err(io::Error::other)
                    }
                });
                let mut http = http1::Builder::new();
                http.keep_alive(false);
                let _ = http.serve_connection(TokioIo::new(socket), service).await;
            }
        });
        Ok(Self {
            base,
            requests,
            worker,
        })
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

fn respond(reply: WireReply) -> hyper::http::Result<Response<Channel<Bytes, io::Error>>> {
    let content_type = if (200..300).contains(&reply.status) {
        "text/event-stream"
    } else {
        "application/json"
    };
    let response = Response::builder().status(reply.status);
    let mut builder = response.header("content-type", content_type);
    if let Some(retry_after) = reply.retry_after {
        builder = builder.header("retry-after", retry_after);
    }
    let (mut sender, stream) = Channel::new(1);
    tokio::spawn(async move {
        let _ = sender.send(Frame::data(Bytes::from(reply.body))).await;
        if let Some(delay) = reply.disconnect_delay_ms {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            sender.abort(io::Error::other("fixture disconnected"));
        }
    });
    builder.body(stream)
}
