//! The reader thread: one blocking event stream, the replacements it builds
//! when the backend asks, and the per-frame refreshes it raises.
use super::*;

/// The first attachment: its command peer, its event stream when the service
/// answered, and why that stream is not open when it is not.
pub(super) struct First {
    pub(super) rpc: Box<dyn Commands>,
    pub(super) stream: Option<Box<dyn Events>>,
    pub(super) refusal: Option<Event>,
}

/// Subscribe the first attachment to the watched Session.
/// A refused subscribe is returned so the bridge reports its cause rather
/// than a quiet reconnect. A window opened just before its service is ready
/// starts detached, and recovery attaches it once the service answers, still
/// held to the launcher's pin until it first does.
pub(super) fn first_attachment(
    config: &mut Config,
    attached: Result<crate::service::Attached, crate::service::AttachError>,
    session: &Arc<std::sync::Mutex<WatchedSessions>>,
) -> Result<First, crate::service::AttachError> {
    match attached {
        Ok(crate::service::Attached {
            commands,
            events: mut stream,
            ..
        }) => {
            // The launcher pins the initial attachment. Later recovery reads
            // the current original profile and verifies its newly published
            // Product.
            config.expected = None;
            stream.adopt_watched(current_watched(session));
            stream.subscribe();
            let refusal = (!stream.subscribed()).then(|| stream.refusal()).flatten();
            Ok(First {
                rpc: commands,
                stream: Some(stream),
                refusal: refusal.map(|error| Event::Failed {
                    reason: error.to_string(),
                }),
            })
        }
        // Reject the damaged publication, but keep the reader and its launch
        // pin. Only a fresh, verified attachment can clear this refusal.
        Err(error @ crate::service::AttachError::InvalidReceipt(_)) => Ok(First {
            rpc: Box::new(crate::service::Detached),
            stream: None,
            refusal: Some(Event::Unverified {
                reason: error.to_string(),
            }),
        }),
        Err(error) if error.startup_pending() => Ok(First {
            rpc: Box::new(crate::service::Detached),
            stream: None,
            refusal: Some(Event::Failed {
                reason: format!("service not ready: {error}"),
            }),
        }),
        Err(error) => Err(error),
    }
}

/// One replacement that passed its checks but is not installed yet.
///
/// The two connections are deliberately named: `rpc` carries commands and
/// `stream` carries events, and a swap of the two would still compile.
struct Built {
    rpc: Box<dyn Commands>,
    stream: Box<dyn Events>,
    cancel: Option<Cancel>,
}

/// Open one replacement subscription, naming the Session watched right now.
///
/// `Ok(None)` means the window selected another Session while this handshake
/// was in flight. The built connection is DROPPED, which closes its socket and
/// withdraws the lease it took for the Session the window left; adopting it
/// would keep serving a stale lease while the Session now shown has none.
fn build_replacement(
    config: &Config,
    bounds: Bounds,
    session: &Arc<std::sync::Mutex<WatchedSessions>>,
    expected: u64,
    shared: &AtomicU64,
    offer: Option<grapt_client::client::ResumeToken>,
) -> Result<Option<Built>, ReplacementError> {
    let crate::service::Attached {
        commands: rpc,
        events: mut next,
        ..
    } = config.attach(bounds).map_err(ReplacementError::Attach)?;
    // Every replacement adopts the Sessions this window watches, so a
    // reconnect inside the grace keeps every claim instead of starting fresh.
    next.adopt_watched(current_watched(session));
    // The subscribe carries the client's offer only under the token's binding.
    next.resume_from(offer);
    next.subscribe();
    if !next.subscribed() {
        // The subscribe's own refusal (a 401, say), never a vague failure; a
        // service too old for this client keeps its typed refusal.
        return Err(match next.refusal() {
            Some(refusal @ TransportError::ServerTooOld { .. }) => {
                ReplacementError::TooOld(refusal)
            }
            Some(refusal) => ReplacementError::Subscribe(refusal),
            None => ReplacementError::NoSubscription,
        });
    }
    if shared.load(Ordering::Acquire) != expected {
        return Ok(None);
    }
    let cancel = next
        .cancellation()
        .map_err(ReplacementError::Cancellation)?;
    Ok(Some(Built {
        rpc,
        stream: next,
        cancel,
    }))
}

/// What the reader does after one replacement attempt.
enum Replacement {
    /// A verified attachment is installed; read from it.
    Read,
    /// Nothing was installed: wait for the backend to ask again.
    Retry,
    /// A handoff closed, so this reader is finished.
    Stop,
}

/// The reader's shared outputs, so one replacement attempt stays one call.
pub(super) struct Reader {
    pub(super) config: Config,
    pub(super) bounds: Bounds,
    pub(super) session: Arc<std::sync::Mutex<WatchedSessions>>,
    pub(super) generation: Arc<AtomicU64>,
    /// The stream being read; `None` once it ended, so its subscription is
    /// released before a replacement asks for another.
    pub(super) stream: Option<Box<dyn Events>>,
    pub(super) valid: Arc<AtomicBool>,
    pub(super) handoff: SyncSender<Delivery>,
    pub(super) wake: SyncSender<()>,
    pub(super) custody: SharedCustody,
    pub(super) suppress: Suppress,
    pub(super) retry: Receiver<()>,
    /// The stream being read lost live events. Each attachment has its own.
    pub(super) lost: Arc<AtomicBool>,
    pub(super) authority: Arc<AtomicBool>,
    pub(super) sessions: Arc<AtomicBool>,
    /// Frames queued in the handoff, shared with the backend.
    pub(super) queued: Arc<AtomicU64>,
}

/// Queue `frame` for the backend, counted before it is sent so an answer that
/// arrives meanwhile waits for it. False when the backend has gone.
fn hand_off(reader: &Reader, frame: FramePoll) -> bool {
    reader.queued.fetch_add(1, Ordering::AcqRel);
    if reader.handoff.send(Delivery::Frame(frame)).is_ok() {
        return true;
    }
    reader.queued.fetch_sub(1, Ordering::AcqRel);
    false
}

/// Open one replacement and hand its barrier to the backend.
fn deliver_replacement(reader: &mut Reader) -> Replacement {
    let built = reader.generation.load(Ordering::Acquire);
    // The ended stream goes first: a service with one subscription slot
    // would refuse the replacement while it is held.
    reader.stream = None;
    let (offer, suffix) = resume::offer(&reader.custody);
    let result = build_replacement(
        &reader.config,
        reader.bounds,
        &reader.session,
        built,
        &reader.generation,
        offer.clone(),
    );
    let (result, next_step) = match result {
        Ok(Some(Built {
            rpc,
            stream,
            cancel,
        })) => {
            // A window that opened detached was held to the launcher's pin
            // until now; like any other, it accepts a republished Product next.
            reader.config.expected = None;
            reader.valid = Arc::new(AtomicBool::new(true));
            reader.lost = Arc::new(AtomicBool::new(false));
            reader.suppress = resume::record(
                &reader.custody,
                &reader.valid,
                stream.as_ref(),
                offer,
                suffix,
            );
            reader.stream = Some(stream);
            (
                Ok(Box::new(Attachment {
                    rpc,
                    cancel,
                    valid: reader.valid.clone(),
                    lost: reader.lost.clone(),
                })),
                Replacement::Read,
            )
        }
        // A stale build is still reported, or the backend's barrier never
        // arrives and it waits forever. `Stale` hands the decision back to build
        // again for the Session selected now.
        Ok(None) => {
            if reader.handoff.send(Delivery::Stale).is_err() {
                return Replacement::Stop;
            }
            let _ = reader.wake.try_send(());
            return Replacement::Retry;
        }
        Err(reason) => (Err(reason), Replacement::Retry),
    };
    if reader
        .handoff
        .send(Delivery::Replacement(result, built))
        .is_err()
    {
        return Replacement::Stop;
    }
    let _ = reader.wake.try_send(());
    next_step
}

/// Read until the bridge goes away: each stream until it gaps or closes,
/// then the replacement the backend asks for.
pub(super) fn read_events(mut reader: Reader) {
    // Read fresh at each reconnect: a window that switched Sessions
    // must not reopen the previous one's attachment.
    let mut reconnect_needed = !reader.stream.as_ref().is_some_and(|s| s.subscribed());
    loop {
        if reconnect_needed {
            if reader.retry.recv().is_err() {
                return;
            }
            match deliver_replacement(&mut reader) {
                Replacement::Read => {}
                Replacement::Retry => continue,
                Replacement::Stop => return,
            }
        }
        // Read until the stream gaps or closes; either way the
        // next pass waits for the backend to ask for a replacement.
        reconnect_needed = true;
        loop {
            let frame = match reader.stream.as_mut().map(|stream| stream.wait_frame()) {
                Some(Ok(frame)) => frame,
                Some(Err(_)) | None => FramePoll::Closed,
            };
            // A gap loses live events, not the service: the RPC
            // attachment stays valid so input and stop keep working
            // while the view resynchronises.
            if frame == FramePoll::Gap {
                // Raised on this stream's own flag, never queued: a backend
                // busy replacing the stream cannot hold the reader here, and
                // an answer that arrives after it waits until the client has
                // seen the loss.
                reader.lost.store(true, Ordering::Release);
                let _ = reader.wake.try_send(());
                break;
            }
            if frame == FramePoll::Closed {
                // Preserve the live-only prefix, including a stop reason.
                reader.valid.store(false, Ordering::Release);
                if !hand_off(&reader, frame) {
                    return;
                }
                let _ = reader.wake.try_send(());
                break;
            }
            let (id, text) = match &frame {
                FramePoll::Frame(text) => (None, Some(text)),
                FramePoll::Positioned { id, data } => (Some(id.as_str()), Some(data)),
                _ => (None, None),
            };
            if let Some(text) = text {
                let (permissions, catalog) = resume::frame_flags(id, text, &mut reader.suppress);
                if permissions {
                    reader.authority.store(true, Ordering::Release);
                }
                if catalog {
                    reader.sessions.store(true, Ordering::Release);
                }
            }
            // Wait for room rather than drop: a view that falls
            // behind holds the stream back. Only the bridge going
            // away ends the wait.
            if !hand_off(&reader, frame) {
                reader.valid.store(false, Ordering::Release);
                return;
            }
            let _ = reader.wake.try_send(());
        }
    }
}
