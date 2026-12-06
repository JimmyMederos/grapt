//! A real HTTP/1.1 service on loopback, served by hyper, for tests that must
//! see the framing a production service writes. A reply declares no length,
//! so hyper sends every one in `Transfer-Encoding: chunked`, one chunk per
//! piece the test names.
use bytes::Bytes;
use http_body_util::{channel::Channel, BodyExt};
use hyper::{body::Incoming, server::conn::http1, service::service_fn, Request, Response};
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

type Body = Channel<Bytes, std::io::Error>;

/// One request as the service received it.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    pub(crate) method: String,
    /// The path without its query.
    pub(crate) path: String,
    pub(crate) query: String,
    pub(crate) body: Vec<u8>,
}

/// What the service answers.
pub(crate) enum Reply {
    /// A status and its body, each piece written as its own chunk.
    Chunks(u16, Vec<Vec<u8>>),
    /// A body fed piece by piece until its sender is dropped, which ends it.
    Stream(mpsc::Receiver<Vec<u8>>),
    /// A reply decided now and sent once the test releases it.
    Later(oneshot::Receiver<Reply>),
}

impl Reply {
    /// A JSON reply whose body is split into pieces of at most `size` bytes.
    pub(crate) fn split(body: &[u8], size: usize) -> Self {
        Self::Chunks(200, body.chunks(size.max(1)).map(<[u8]>::to_vec).collect())
    }
}

/// An open event stream the test feeds from its own thread.
pub(crate) struct Feed(mpsc::Sender<Vec<u8>>);

impl Feed {
    pub(crate) fn open() -> (Self, Reply) {
        let (sender, receiver) = mpsc::channel(64);
        (Self(sender), Reply::Stream(receiver))
    }
    /// A stream whose first piece is `first`, opened from inside the service.
    pub(crate) fn open_with(first: &[u8]) -> (Self, Reply) {
        let (sender, receiver) = mpsc::channel(64);
        // A fresh channel has room for its first piece.
        let _ = sender.try_send(first.to_vec());
        (Self(sender), Reply::Stream(receiver))
    }
    pub(crate) fn send(&self, bytes: &[u8]) -> bool {
        self.0.blocking_send(bytes.to_vec()).is_ok()
    }
}

pub(crate) struct HyperPeer {
    pub(crate) address: std::net::SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    worker: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}

impl HyperPeer {
    /// Serve every request with `answer` until dropped.
    pub(crate) fn start(
        answer: impl Fn(&Seen) -> Reply + Send + Sync + 'static,
    ) -> super::Result<Self> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let (shutdown, stopped) = oneshot::channel();
        let answer: Arc<dyn Fn(&Seen) -> Reply + Send + Sync> = Arc::new(answer);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()?;
        let worker = std::thread::spawn(move || runtime.block_on(serve(listener, answer, stopped)));
        Ok(Self {
            address,
            shutdown: Some(shutdown),
            worker: Some(worker),
        })
    }
}

impl Drop for HyperPeer {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

async fn serve(
    listener: std::net::TcpListener,
    answer: Arc<dyn Fn(&Seen) -> Reply + Send + Sync>,
    mut stopped: oneshot::Receiver<()>,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let socket = tokio::select! {
            _ = &mut stopped => break,
            accepted = listener.accept() => accepted?.0,
        };
        let answer = answer.clone();
        connections.spawn(async move {
            let service = service_fn(move |request: Request<Incoming>| {
                let answer = answer.clone();
                async move {
                    let (head, body) = request.into_parts();
                    let body = body
                        .collect()
                        .await
                        .map(|whole| whole.to_bytes().to_vec())
                        .unwrap_or_default();
                    let seen = Seen {
                        method: head.method.as_str().to_owned(),
                        path: head.uri.path().to_owned(),
                        query: head.uri.query().unwrap_or_default().to_owned(),
                        body,
                    };
                    let mut reply = answer(&seen);
                    while let Reply::Later(later) = reply {
                        reply = later.await.unwrap_or(Reply::Chunks(503, Vec::new()));
                    }
                    respond(reply)
                }
            });
            // A connection the client abandons ends in an error; that is the
            // client's business, not the service's.
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(socket), service)
                .await;
        });
    }
    connections.shutdown().await;
    Ok(())
}

fn respond(reply: Reply) -> Result<Response<Body>, hyper::http::Error> {
    let (status, kind, body) = match reply {
        Reply::Chunks(status, pieces) => {
            let (mut sender, body) = Channel::new(pieces.len().max(1));
            for piece in pieces {
                // Capacity holds every piece, so no send can be refused.
                let _ = sender.try_send(hyper::body::Frame::data(Bytes::from(piece)));
            }
            (status, "application/json", body)
        }
        Reply::Stream(mut pieces) => {
            let (mut sender, body) = Channel::new(1);
            tokio::spawn(async move {
                while let Some(piece) = pieces.recv().await {
                    if sender.send_data(Bytes::from(piece)).await.is_err() {
                        return;
                    }
                }
            });
            (200, "text/event-stream", body)
        }
        Reply::Later(_) => (503, "application/json", Channel::new(1).1),
    };
    Response::builder()
        .status(status)
        .header("content-type", kind)
        .body(body)
}
