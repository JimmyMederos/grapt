//! An HTTP/1.1 provider on a real loopback socket, shared by runtime and app tests.
use std::{collections::VecDeque, io, sync::mpsc, time::Duration};

use http_body_util::{channel::Channel, BodyExt};
use hyper::{
    body::{Bytes, Frame, Incoming},
    http::request::Parts,
    server::conn::http1,
    service::service_fn,
    Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use serde_json::Value;

#[derive(Clone, Copy)]
pub(crate) struct WireReply {
    pub status: StatusCode,
    pub body: &'static str,
    pub trailer: Option<&'static str>,
    pub retry_after: Option<&'static str>,
    pub disconnect: bool,
}

pub(crate) struct Endpoint {
    pub base: String,
    pub requests: mpsc::Receiver<(Parts, Value)>,
    worker: tokio::task::JoinHandle<()>,
}

impl Endpoint {
    pub(crate) async fn bind<T: Copy + Send + 'static>(
        script: impl IntoIterator<Item = T>,
        exhausted: T,
        reply: fn(T) -> WireReply,
    ) -> io::Result<Self> {
        let mut script: VecDeque<_> = script.into_iter().collect();
        let (seen, requests) = mpsc::sync_channel(20);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let worker = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let next = script.pop_front().unwrap_or(exhausted);
                let service = service_fn(|request: Request<Incoming>| {
                    let seen = &seen;
                    async move {
                        let (head, body) = request.into_parts();
                        let payload = body.collect().await?.to_bytes();
                        seen.try_send((head, serde_json::from_slice(&payload)?))?;
                        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(respond(reply(
                            next, chat,
                        ))?)
                    }
                });
                let _ = http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(TokioIo::new(socket), service)
                    .await;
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
    let content_type = if reply.status.is_success() {
        "text/event-stream"
    } else {
        "application/json"
    };
    let mut builder = Response::builder()
        .status(reply.status)
        .header("content-type", content_type);
    if let Some(retry_after) = reply.retry_after {
        builder = builder.header("retry-after", retry_after);
    }
    let (mut sender, stream) = Channel::new(1);
    tokio::spawn(async move {
        let _ = sender
            .send(Frame::data(Bytes::from_static(reply.body.as_bytes())))
            .await;
        if let Some(trailer) = reply.trailer {
            let _ = sender
                .send(Frame::data(Bytes::from_static(trailer.as_bytes())))
                .await;
        }
        if reply.disconnect {
            tokio::time::sleep(Duration::from_millis(75)).await;
            sender.abort(io::Error::other("fixture disconnected"));
        }
    });
    builder.body(stream)
}
