//! Duplex request dispatch, bounded concurrency, correlation, and shutdown.

use std::collections::{BTreeSet, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
use serde_json::json;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, Mutex, Notify, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

use super::diagnostics::DiagnosticOutput;
use super::door::MAX_CALLS;
use super::peer::{AcpConnectionError, Outbound, Peer, WRITE_ALLOWANCE};
use super::wire::{Frame, FrameRead, FrameReader, Inbound, RpcFault, RpcId};
use super::AcpService;
use crate::CliLimits;

/// ACP output includes the complete JSON envelope and its trailing newline.
pub(crate) const FRAME_BYTES: usize = crate::bounds::MAX_STDIN_RECORD_BYTES;

/// How long a closing connection lets its queued diagnostics reach stderr.
const DIAGNOSTIC_FLUSH: Duration = Duration::from_secs(1);

enum RequestAdmission {
    Admitted(tokio::sync::OwnedSemaphorePermit),
    Duplicate,
    Busy,
}

pub(crate) async fn run_connection<R, W, E>(
    service: Arc<AcpService>,
    input: R,
    output: W,
    diagnostics: E,
    limits: CliLimits,
) -> Result<(), AcpConnectionError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    E: AsyncWrite + Unpin + Send + 'static,
{
    let maximum = limits.values().acp_inflight;
    let (outbound, inbound) = mpsc::channel(maximum);
    let frame_bytes = limits.values().stdin_record_bytes.min(FRAME_BYTES);
    let peer = Peer::new(outbound, frame_bytes);
    service.bind_peer(peer.clone())?;
    // Owned here, not by the stdout writer, so the cleanup after a broken
    // stdout can still report on stderr.
    let diagnostics = Arc::new(DiagnosticOutput::start(
        diagnostics,
        Arc::clone(&service.timing),
    ));
    let mut writer = tokio::spawn(write_output(
        inbound,
        output,
        Arc::clone(&diagnostics),
        frame_bytes,
        Arc::clone(&service.timing),
    ));
    let dispatch = ConnectionDispatch {
        service,
        peer,
        semaphore: Arc::new(Semaphore::new(maximum)),
        door: Arc::new(Semaphore::new(MAX_CALLS)),
        active: Arc::new(Mutex::new(BTreeSet::new())),
        maximum,
        batch_drained: Arc::new(Notify::new()),
    };
    let mut tasks = JoinSet::new();
    let mut interrupts = CancelInterrupts::new(maximum);
    let mut reader = FrameReader::new(input, limits);

    let result = loop {
        tokio::select! {
            biased;
            written = &mut writer => {
                break match written {
                    Ok(result) => result,
                    Err(_) => Err(AcpConnectionError::Task),
                };
            }
            completed = tasks.join_next(), if !tasks.is_empty() => {
                match completed {
                    Some(Ok(Ok(()))) => {}
                    Some(Ok(Err(error))) => break Err(error),
                    Some(Err(_)) => break Err(AcpConnectionError::Task),
                    None => {}
                }
            }
            settled = interrupts.settle_one(), if interrupts.is_busy() => {
                if settled.is_err() {
                    break Err(AcpConnectionError::Task);
                }
            }
            frame = reader.next() => {
                match frame {
                    Ok(FrameRead::Eof) => break Ok(()),
                    Ok(frame) => {
                        match dispatch.frame(frame, &mut tasks, interrupts.has_room()).await {
                            Ok(Some(interrupt)) => interrupts.enqueue(interrupt),
                            Ok(None) => {}
                            Err(error) => break Err(error),
                        }
                        if !reader.has_buffered_frame() {
                            dispatch.batch_drained.notify_waiters();
                        }
                    }
                    Err(error) => break Err(AcpConnectionError::Read(error.kind())),
                }
            }
        }
    };

    tasks.abort_all();
    interrupts.abort_all();
    while tasks.join_next().await.is_some() {}
    interrupts.drain().await;
    // The client is gone however the loop ended: releasing its windows lets
    // the service stop the turns it left running.
    dispatch.service.windows.release_all();
    dispatch.peer.drain().await;
    if !writer.is_finished() {
        writer.abort();
        let _writer_stopped = writer.await;
    }
    if let Ok(diagnostics) = Arc::try_unwrap(diagnostics) {
        diagnostics.finish(DIAGNOSTIC_FLUSH).await;
    }
    result
}

struct ConnectionDispatch {
    service: Arc<AcpService>,
    peer: Peer,
    semaphore: Arc<Semaphore>,
    /// `_grapt/api` calls, apart from the protocol's own requests so that
    /// however many wait, a prompt is still admitted.
    door: Arc<Semaphore>,
    active: Arc<Mutex<BTreeSet<RpcId>>>,
    maximum: usize,
    batch_drained: Arc<Notify>,
}

/// Cancel interrupts in flight, with their own capacity so cancellation still
/// reaches the service while prompts hold every request slot. At most one
/// pool's worth runs and one more waits. While both are full a cancel is
/// refused before it marks anything cancelled, so every cancel the connection
/// accepted has its interrupt sent, and the reader never stops.
struct CancelInterrupts<F> {
    running: JoinSet<()>,
    queued: VecDeque<F>,
    maximum: usize,
}

impl<F> CancelInterrupts<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    fn new(maximum: usize) -> Self {
        Self {
            running: JoinSet::new(),
            queued: VecDeque::new(),
            maximum,
        }
    }

    /// Whether another cancel's interrupt can be accepted.
    fn has_room(&self) -> bool {
        self.queued.len() < self.maximum
    }

    fn is_busy(&self) -> bool {
        !self.running.is_empty()
    }

    /// Run the interrupt now or queue it. A cancel is prepared only while
    /// [`Self::has_room`], so the queue never exceeds its bound.
    fn enqueue(&mut self, interrupt: F) {
        if self.running.len() < self.maximum {
            self.running.spawn(interrupt);
        } else {
            self.queued.push_back(interrupt);
        }
    }

    /// Wait for one running interrupt and start the next queued one.
    async fn settle_one(&mut self) -> Result<(), tokio::task::JoinError> {
        let settled = self.running.join_next().await;
        if let Some(interrupt) = self.queued.pop_front() {
            self.running.spawn(interrupt);
        }
        settled.unwrap_or(Ok(()))
    }

    fn abort_all(&mut self) {
        self.running.abort_all();
        self.queued.clear();
    }

    async fn drain(&mut self) {
        while self.running.join_next().await.is_some() {}
    }
}

impl ConnectionDispatch {
    async fn frame(
        &self,
        frame: FrameRead,
        tasks: &mut JoinSet<Result<(), AcpConnectionError>>,
        interrupt_room: bool,
    ) -> Result<Option<impl Future<Output = ()> + Send + 'static>, AcpConnectionError> {
        let frame = match frame {
            FrameRead::Frame(frame) => frame,
            FrameRead::Eof => return Ok(None),
            FrameRead::TooLarge { maximum } => {
                let fault = RpcFault::invalid_request(format!("ACP frame exceeds {maximum} bytes"));
                self.peer.message(Inbound::failure(None, &fault)).await?;
                return Ok(None);
            }
        };
        let inbound = Inbound::decode(&frame);
        if let Ok(Inbound::Request { id, .. }) | Err((Some(id), _)) = &inbound {
            if !refusal_fits(id, self.peer.frame_limit())? {
                let fault =
                    RpcFault::invalid_request("ACP request id exceeds the response frame bound");
                self.peer.message(Inbound::failure(None, &fault)).await?;
                return Ok(None);
            }
        }
        match inbound {
            Ok(Inbound::Request { id, method, params }) => {
                self.request(tasks, id, method, params).await?;
            }
            Ok(Inbound::Notification { method, params }) => {
                if method == "session/cancel" && !interrupt_room {
                    // Refused before it marks the turn cancelled: a cancel
                    // whose interrupt cannot be sent must not look accepted.
                    self.peer.diagnostic(format!(
                        "ACP cancel refused: {} interrupts already wait to be sent; \
                         the turn keeps running, so cancel it again",
                        2 * self.maximum
                    ));
                    return Ok(None);
                }
                match self
                    .service
                    .clone()
                    .prepare_notification(&method, params)
                    .await
                {
                    Ok(Some(interrupt)) => {
                        let peer = self.peer.clone();
                        // Keep the HTTP future off the connection loop's stack.
                        let interrupt = Box::pin(interrupt);
                        return Ok(Some(async move {
                            if let Err(fault) = interrupt.await {
                                notification_refused(&peer, fault);
                            }
                        }));
                    }
                    Ok(None) => {}
                    Err(fault) => notification_refused(&self.peer, fault),
                }
            }
            Ok(Inbound::Response { id, result }) => {
                if !self.peer.response(&id, result).await {
                    self.peer
                        .diagnostic("ACP response carried an unknown or stale id");
                }
            }
            Err((id, fault)) => {
                send_response(
                    &self.peer,
                    id.as_ref(),
                    Inbound::failure(id.as_ref(), &fault),
                    None,
                )
                .await?;
            }
        }
        Ok(None)
    }

    async fn request(
        &self,
        tasks: &mut JoinSet<Result<(), AcpConnectionError>>,
        id: RpcId,
        method: String,
        params: Value,
    ) -> Result<(), AcpConnectionError> {
        let door = self.service.opens_door(&method);
        let (pool, maximum) = if door {
            (&self.door, MAX_CALLS)
        } else {
            (&self.semaphore, self.maximum)
        };
        let fault = match admit_request(&self.active, pool, &id).await {
            RequestAdmission::Admitted(permit) => {
                let (timing, batch) = if method == "session/prompt" {
                    let timing = super::session::session_id(&params)
                        .ok()
                        .map(|session| self.service.timing.context(session));
                    // A task on another worker must not submit before a cancel
                    // already buffered behind its prompt has been dispatched.
                    (timing, Some(self.batch_drained.clone().notified_owned()))
                } else {
                    (None, None)
                };
                let room = door.then(|| answer_room(&id, self.peer.frame_limit()));
                let service = self.service.clone();
                let request = service.prepare_request(method, params, room).await;
                let peer = self.peer.clone();
                let active = self.active.clone();
                tasks.spawn(async move {
                    let _permit = permit;
                    if let Some(batch) = batch {
                        batch.await;
                    }
                    let result = request.await;
                    let message = match result {
                        Ok(result) => Frame::success(&id, result),
                        Err(fault) => Inbound::failure(Some(&id), &fault).into(),
                    };
                    let written = send_response(&peer, Some(&id), message, timing).await;
                    remove_active(&active, &id).await;
                    written
                });
                return Ok(());
            }
            RequestAdmission::Duplicate => RpcFault::invalid_request("duplicate active request id"),
            RequestAdmission::Busy => RpcFault::server_busy(maximum),
        };
        send_response(
            &self.peer,
            Some(&id),
            Inbound::failure(Some(&id), &fault),
            None,
        )
        .await
    }
}

fn notification_refused(peer: &Peer, fault: RpcFault) {
    peer.diagnostic(format!(
        "ACP notification refused: {} ({})",
        fault.message, fault.code
    ));
}

/// An admitted ID must fit the fallback error with its exact JSON escaping.
fn refusal_fits(id: &RpcId, maximum: usize) -> Result<bool, AcpConnectionError> {
    let value = Inbound::failure(Some(id), &response_overflow(maximum));
    let encoded = serde_json::to_vec(&value).map_err(|_| AcpConnectionError::Task)?;
    Ok(encoded.len() < maximum)
}

/// What a result may take of the line that answers `id`. The `null` it is
/// measured beside leaves the newline its place, and the line short of its
/// bound.
fn answer_room(id: &RpcId, maximum: usize) -> usize {
    let envelope = Inbound::success(id, Value::Null).to_string().len();
    maximum.saturating_sub(envelope)
}

fn response_overflow(maximum: usize) -> RpcFault {
    RpcFault::internal(format!(
        "ACP response exceeded the {maximum}-byte frame bound"
    ))
}

async fn send_response(
    peer: &Peer,
    id: Option<&RpcId>,
    message: impl Into<Frame>,
    timing: Option<grapt_types::timing::TimingContext>,
) -> Result<(), AcpConnectionError> {
    match peer.message_with_timing(message, timing).await {
        Err(AcpConnectionError::OutputFrameTooLarge { maximum }) => {
            peer.message(Inbound::failure(id, &response_overflow(maximum)))
                .await
        }
        result => result,
    }
}

async fn write_output<W>(
    mut messages: mpsc::Receiver<Outbound>,
    mut output: W,
    diagnostics: Arc<DiagnosticOutput>,
    maximum: usize,
    observer: Arc<super::timing::AcpTiming>,
) -> Result<(), AcpConnectionError>
where
    W: AsyncWrite + Unpin,
{
    while let Some(message) = messages.recv().await {
        match message {
            Outbound::Message {
                value,
                settled,
                timing,
            } => {
                let result = write_message(&mut output, &value, maximum, timing.as_ref()).await;
                // An oversized frame is refused before any byte is written, so
                // the stream stays intact: only its sender learns of it.
                let failed = result.as_ref().is_err_and(|error| {
                    !matches!(error, AcpConnectionError::OutputFrameTooLarge { .. })
                });
                let _settled = settled.send(result);
                let (samples, lost) = observer.drain();
                for sample in samples {
                    let diagnostic = format!("GRAPT_PROVIDER_DISPATCH clock=acp_monotonic tail_stage={:?} class={:?} session={} start_ms={} end_ms={} clock_order={}\n", sample.stage, sample.scope.class, sample.scope.session.as_ref().map_or("none", grapt_types::SessionId::as_str), sample.start.as_millis(), sample.end.as_millis(), if sample.end >= sample.start { "ordered" } else { "inverted" });
                    diagnostics.send(diagnostic);
                }
                if lost != 0 {
                    diagnostics.send(format!(
                        "GRAPT_PROVIDER_TAIL_LOSS acp_count_at_least={lost}"
                    ));
                }
                if failed {
                    return Err(AcpConnectionError::OutputClosed);
                }
            }
            Outbound::Diagnostic(message) => {
                diagnostics.send(message);
            }
        }
    }
    Ok(())
}

async fn write_message(
    output: &mut (impl AsyncWrite + Unpin),
    value: &impl serde::Serialize,
    maximum: usize,
    timing: Option<&grapt_types::timing::TimingContext>,
) -> Result<(), AcpConnectionError> {
    let mut bytes = serde_json::to_vec(value).map_err(|_| AcpConnectionError::Task)?;
    bytes.push(b'\n');
    if bytes.len() > maximum {
        return Err(AcpConnectionError::OutputFrameTooLarge { maximum });
    }
    let write = timing.map(|context| context.span(grapt_types::timing::TimingStage::AcpWrite));
    tokio::time::timeout(WRITE_ALLOWANCE, output.write_all(&bytes))
        .await
        .map_err(|_| AcpConnectionError::WriteTimeout)?
        .map_err(|error| AcpConnectionError::Write(error.kind()))?;
    drop(write);
    let _flush = timing.map(|context| context.span(grapt_types::timing::TimingStage::AcpFlush));
    tokio::time::timeout(WRITE_ALLOWANCE, output.flush())
        .await
        .map_err(|_| AcpConnectionError::WriteTimeout)?
        .map_err(|error| AcpConnectionError::Write(error.kind()))
}

async fn insert_active(active: &Mutex<BTreeSet<RpcId>>, id: &RpcId) -> bool {
    active.lock().await.insert(id.clone())
}

async fn remove_active(active: &Mutex<BTreeSet<RpcId>>, id: &RpcId) {
    active.lock().await.remove(id);
}

async fn admit_request(
    active: &Arc<Mutex<BTreeSet<RpcId>>>,
    semaphore: &Arc<Semaphore>,
    id: &RpcId,
) -> RequestAdmission {
    if !insert_active(active, id).await {
        return RequestAdmission::Duplicate;
    }
    match semaphore.clone().try_acquire_owned() {
        Ok(permit) => RequestAdmission::Admitted(permit),
        Err(_) => {
            remove_active(active, id).await;
            RequestAdmission::Busy
        }
    }
}

#[allow(dead_code)]
fn _join_is_send<T: Send>(handle: JoinHandle<T>) -> JoinHandle<T> {
    handle
}

#[cfg(test)]
#[path = "transport_backpressure_tests.rs"]
mod backpressure_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[derive(Debug)]
    struct TickClock(std::sync::atomic::AtomicI64);
    impl grapt_types::ClockAuthority for TickClock {
        fn now(&self) -> grapt_types::Timestamp {
            grapt_types::Timestamp::from_millis(
                self.0.fetch_add(5, std::sync::atomic::Ordering::Relaxed),
            )
        }
    }

    #[tokio::test]
    async fn acp_transport_write_and_flush_keep_distinct_injected_boundaries(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use grapt_types::timing::TimingStage;
        let observer = super::super::timing::AcpTiming::bounded(Arc::new(TickClock(
            std::sync::atomic::AtomicI64::new(100),
        )));
        let context = observer.context("ses_transport_tail".parse()?);
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        let value = json!({"jsonrpc":"2.0", "id":1, "result":{"stopReason":"end_turn"}});
        write_message(&mut writer, &value, 1024, Some(&context)).await?;
        let mut expected = serde_json::to_vec(&value)?;
        expected.push(b'\n');
        let mut actual = vec![0; expected.len()];
        reader.read_exact(&mut actual).await?;
        assert_eq!(actual, expected, "timing must preserve the response frame");
        let (samples, lost) = observer.drain();
        assert_eq!(lost, 0);
        assert_eq!(samples.len(), 2);
        for (sample, stage, start, end) in [
            (&samples[0], TimingStage::AcpWrite, 100, 105),
            (&samples[1], TimingStage::AcpFlush, 110, 115),
        ] {
            assert_eq!(sample.stage, stage);
            assert_eq!(sample.scope, context.scope);
            assert_eq!(
                (sample.start.as_millis(), sample.end.as_millis()),
                (start, end)
            );
        }
        drop(reader);
        assert!(matches!(
            write_message(&mut writer, &value, 1024, Some(&context)).await,
            Err(AcpConnectionError::Write(_))
        ));
        let (samples, lost) = observer.drain();
        assert_eq!(lost, 0);
        assert_eq!(
            samples.len(),
            1,
            "failed write must settle its span without claiming a flush"
        );
        assert_eq!(samples[0].stage, TimingStage::AcpWrite);
        assert_eq!(
            (samples[0].start.as_millis(), samples[0].end.as_millis()),
            (120, 125)
        );
        Ok(())
    }

    /// The interrupt queue reports when it is full, so no cancel is accepted
    /// past its bound, and every interrupt it accepted is sent.
    #[tokio::test]
    async fn the_interrupt_queue_sends_every_interrupt_it_accepts() {
        let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = Arc::new(Semaphore::new(0));
        let mut interrupts = CancelInterrupts::new(1);
        let mut accepted = 0;
        while interrupts.has_room() {
            let (sent, release) = (Arc::clone(&sent), Arc::clone(&release));
            interrupts.enqueue(async move {
                if let Ok(permit) = release.acquire().await {
                    permit.forget();
                }
                sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            });
            accepted += 1;
            assert!(accepted <= 2, "the interrupt queue grew past its bound");
        }
        assert_eq!(accepted, 2, "one interrupt runs and one more waits");
        release.add_permits(accepted);
        while interrupts.is_busy() {
            let settled = tokio::time::timeout(Duration::from_secs(1), interrupts.settle_one());
            assert!(settled.await.is_ok_and(|joined| joined.is_ok()));
            assert!(
                interrupts.has_room(),
                "a settled interrupt frees the reader"
            );
        }
        assert_eq!(
            sent.load(std::sync::atomic::Ordering::SeqCst),
            accepted,
            "an accepted cancel's interrupt was never sent"
        );
    }

    #[tokio::test]
    async fn request_admission_refuses_duplicates_and_sheds_excess_concurrency() {
        let active = Arc::new(Mutex::new(BTreeSet::new()));
        let capacity = Arc::new(Semaphore::new(2));
        let first_id = RpcId::Signed(1);
        let second_id = RpcId::Signed(2);
        let third_id = RpcId::Signed(3);

        let RequestAdmission::Admitted(first) = admit_request(&active, &capacity, &first_id).await
        else {
            panic!("first request was not admitted");
        };
        assert!(
            matches!(
                admit_request(&active, &capacity, &first_id).await,
                RequestAdmission::Duplicate
            ),
            "duplicate active request id was admitted"
        );
        let RequestAdmission::Admitted(second) =
            admit_request(&active, &capacity, &second_id).await
        else {
            panic!("second request was not admitted");
        };
        assert!(
            matches!(
                admit_request(&active, &capacity, &third_id).await,
                RequestAdmission::Busy
            ),
            "excess concurrent request was not shed as busy"
        );
        assert!(!active.lock().await.contains(&third_id));

        drop(first);
        remove_active(&active, &first_id).await;
        assert!(matches!(
            admit_request(&active, &capacity, &third_id).await,
            RequestAdmission::Admitted(_)
        ));
        drop(second);
    }
}

#[cfg(test)]
#[path = "transport_frame_tests.rs"]
mod frame_tests;
