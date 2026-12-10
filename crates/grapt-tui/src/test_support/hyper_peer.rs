//! A real HTTP/1.1 service on loopback, served by hyper, for tests that must
//! see the framing a production service writes. A reply declares no length,
//! so hyper sends every body in `Transfer-Encoding: chunked`, and each one is
//! cut at many places: inside a multibyte character, inside the JSON, one
//! byte at a time.
use bytes::Bytes;
use http_body_util::{channel::Channel, BodyExt};
use hyper::{body::Incoming, server::conn::http1, service::service_fn, Request, Response};
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

type Body = Channel<Bytes, std::io::Error>;

/// The chunk sizes every body is cut into, in turn.
const CUTS: [usize; 5] = [1, 2, 5, 13, 4096];

/// One request as the service received it.
pub(crate) struct Seen {
    pub(crate) method: String,
    /// The path without its query.
    pub(crate) path: String,
    pub(crate) query: String,
    pub(crate) body: Vec<u8>,
}

/// What the service answers.
pub(crate) enum Reply {
    Body(u16, Vec<u8>),
    /// An event stream fed until its sender is dropped, which ends it.
    Stream(mpsc::Receiver<Vec<u8>>),
    /// A reply decided now and sent once the test releases it.
    Later(oneshot::Receiver<Reply>),
    /// Close the connection without writing an HTTP response.
    Drop,
}

/// An open event stream.
pub(crate) struct Feed(mpsc::Sender<Vec<u8>>);

impl Feed {
    /// A stream starting with `first`, which may be empty.
    pub(crate) fn open(first: &[u8]) -> (Self, Reply) {
        let (sender, receiver) = mpsc::channel(64);
        // A fresh channel has room for its first piece.
        let _ = sender.try_send(first.to_vec());
        (Self(sender), Reply::Stream(receiver))
    }
    /// Send from outside the service's runtime.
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
                    let body = body.collect().await.map(|whole| whole.to_bytes().to_vec());
                    let seen = Seen {
                        method: head.method.as_str().to_owned(),
                        path: head.uri.path().to_owned(),
                        query: head.uri.query().unwrap_or_default().to_owned(),
                        body: body.unwrap_or_default(),
                    };
                    let mut reply = answer(&seen);
                    while let Reply::Later(later) = reply {
                        reply = later.await.unwrap_or(Reply::Body(503, Vec::new()));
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

fn respond(reply: Reply) -> Result<Response<Body>, std::io::Error> {
    let (mut sender, body) = Channel::new(1);
    let (status, kind, mut pieces) = match reply {
        Reply::Body(status, bytes) => {
            let (send, receive) = mpsc::channel(1);
            let _ = send.try_send(bytes);
            (status, "application/json", receive)
        }
        Reply::Stream(pieces) => (200, "text/event-stream", pieces),
        Reply::Later(_) => (503, "application/json", mpsc::channel(1).1),
        Reply::Drop => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "fixture dropped connection",
            ));
        }
    };
    tokio::spawn(async move {
        let mut cuts = CUTS.iter().cycle();
        while let Some(piece) = pieces.recv().await {
            let mut rest = piece.as_slice();
            while !rest.is_empty() {
                let cut = cuts.next().map_or(1, |cut| *cut).min(rest.len());
                let (chunk, tail) = rest.split_at(cut);
                if sender
                    .send_data(Bytes::copy_from_slice(chunk))
                    .await
                    .is_err()
                {
                    return;
                }
                rest = tail;
            }
        }
    });
    Response::builder()
        .status(status)
        .header("content-type", kind)
        .body(body)
        .map_err(std::io::Error::other)
}
