//! In-process bounded event queue and subscription handle for host consumers.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

use axum::body::Bytes;

use crate::event_stream::limits::SseError;

use super::OfferOutcome;

#[derive(Debug)]
pub(super) struct HostEventQueue {
    maximum: usize,
    state: Mutex<HostEventQueueState>,
    changed: Condvar,
}

#[derive(Debug)]
struct HostEventQueueState {
    frames: VecDeque<Bytes>,
    overflowed: bool,
    closed: bool,
}

impl HostEventQueue {
    pub(super) fn new(maximum: usize, connected: Bytes) -> Self {
        let mut frames = VecDeque::with_capacity(maximum);
        frames.push_back(connected);
        Self {
            maximum,
            state: Mutex::new(HostEventQueueState {
                frames,
                overflowed: false,
                closed: false,
            }),
            changed: Condvar::new(),
        }
    }

    pub(super) fn offer(&self, frame: Bytes) -> OfferOutcome {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return OfferOutcome::Disconnected,
        };
        if state.closed {
            return OfferOutcome::Disconnected;
        }
        if state.frames.len() >= self.maximum {
            state.overflowed = true;
            state.closed = true;
            self.changed.notify_all();
            return OfferOutcome::Overflowed;
        }
        state.frames.push_back(frame);
        self.changed.notify_one();
        OfferOutcome::Delivered
    }

    /// Best-effort queueing for hydration frames: a full or closed queue
    /// loses the frame without ending the stream.
    pub(super) fn offer_soft(&self, frame: Bytes) -> OfferOutcome {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return OfferOutcome::Disconnected,
        };
        if state.closed {
            return OfferOutcome::Disconnected;
        }
        if state.frames.len() >= self.maximum {
            return OfferOutcome::Overflowed;
        }
        state.frames.push_back(frame);
        self.changed.notify_one();
        OfferOutcome::Delivered
    }

    pub(super) fn is_closed(&self) -> bool {
        self.state.lock().map_or(true, |state| state.closed)
    }

    pub(super) fn invalidate(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.overflowed = true;
            state.closed = true;
            self.changed.notify_all();
        }
    }

    pub(super) fn reconcile(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            self.changed.notify_all();
        }
    }

    fn next(&self) -> Result<Option<Bytes>, SseError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| SseError::RegistryUnavailable)?;
        loop {
            if state.overflowed {
                return Err(SseError::SubscriberOverflow);
            }
            if let Some(frame) = state.frames.pop_front() {
                return Ok(Some(frame));
            }
            if state.closed {
                return Ok(None);
            }
            state = self
                .changed
                .wait(state)
                .map_err(|_| SseError::RegistryUnavailable)?;
        }
    }
}

/// One bounded blocking subscription for a supervised host adapter.
///
/// It shares the exact fan-out and overflow policy used by HTTP SSE. Closing a
/// generation wakes a pending `next` without a timer or an ambient polling loop.
#[derive(Debug)]
pub struct DogfoodEventSubscription {
    pub(super) queue: Arc<HostEventQueue>,
    pub(super) hydration_frames: usize,
}

impl DogfoodEventSubscription {
    /// How many frames after `server.connected` restate current state; every
    /// later frame is live.
    pub fn hydration_frames(&self) -> usize {
        self.hydration_frames
    }

    pub fn next_frame(&self) -> Result<Option<Bytes>, SseError> {
        self.queue.next()
    }

    pub fn cancel(&self) {
        self.queue.reconcile();
    }
}

impl Drop for DogfoodEventSubscription {
    fn drop(&mut self) {
        self.cancel();
    }
}
