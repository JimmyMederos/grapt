//! The seat's inbound side: StateEngine's mail notices for the seat's agent,
//! each turned into a wake of the Grapt Sessions bound to it.
//!
//! Only mail sent to the seat by someone else, and not quietly, wakes it.
//! The host's mail notices also report the seat's own sends and each
//! receipt, delivered, read, dismissed or superseded: waking for those would
//! answer every read with another wake.
//!
//! The first subscription starts at the host's head, so mail that arrived
//! before it is owed as one startup wake, paid like any other debt.
//!
//! The subscription resumes after the last notice it handled, so a dropped
//! connection or a restarted host neither repeats nor skips one. A notice
//! whose wake fails is owed: once a subscription is open again, after a wait
//! that grows with each failure until a subscription runs healthy, it is
//! woken after that subscription's first frame. A wake refused or left owed
//! after it was scheduled is owed the same way. Only the newest notice is
//! ever owed, and a fresh notice is owed too, so one wake pays for it and
//! any older debt. A stream that reports lost events starts again from the
//! host's head and, once that stream has delivered a frame, wakes the
//! Sessions once, since a lost notice cannot be told apart. Stopping the seat ends
//! this at once, wherever it is waiting.
use std::time::Duration;

use grapt_stateengine_ipc::{AgentId, Event, EventCursor, EventKind, StreamFrame};
use serde_json::Value;

/// The first wait after a failure; each further failure doubles it.
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(30);

/// Where notices come from: a subscription to the seat agent's mail.
pub(super) trait Source {
    type Feed: Feed;
    /// Subscribe to `agent`'s mail notices after `after`, or from the head.
    async fn subscribe(
        &mut self,
        agent: &AgentId,
        after: Option<EventCursor>,
    ) -> Result<Self::Feed, <Self::Feed as Feed>::Error>;
}

/// One open subscription.
pub(super) trait Feed {
    type Error: std::error::Error;
    async fn next(&mut self) -> Result<StreamFrame, Self::Error>;
}

/// What a notice does: wake the Sessions bound to the seat.
pub(super) trait Wake {
    type Error: std::error::Error;
    /// Wake for `notice`; the same notice keys the same wake.
    async fn wake(&self, agent: &AgentId, notice: &Notice) -> Result<(), Self::Error>;
    /// The next wake owed after an earlier one was refused, or settled with
    /// a later notice still owed to it.
    async fn redrive(&self) -> Redrive<Self::Error>;
}

/// One notice, numbered in the order the stream delivered it. A retry or a
/// re-drive keeps its number, so older debt never stands in for newer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Notice {
    pub(super) seq: u64,
    /// The host's event id, or `lagged:<cursor>` for lost events.
    pub(super) id: String,
}

/// The newer of two notices: one wake reads every message, so the newest
/// stands for all.
pub(super) fn newest(one: Notice, other: Notice) -> Notice {
    if one.seq <= other.seq {
        other
    } else {
        one
    }
}

/// Owe `notice`, unless something newer is owed already.
pub(super) fn owe(owed: &mut Option<Notice>, notice: Notice) {
    *owed = Some(match owed.take() {
        Some(older) => newest(older, notice),
        None => notice,
    });
}

/// A wake the loop owes again.
pub(super) struct Redrive<E> {
    /// The notice to wake for.
    pub(super) notice: Notice,
    /// Why the earlier wake did not happen; `None` when it did, but a later
    /// notice is still owed.
    pub(super) refused: Option<E>,
}

#[derive(Debug, thiserror::Error)]
enum MailError<S: std::error::Error, W: std::error::Error> {
    #[error("{0}")]
    Stream(#[source] S),
    #[error("{0}")]
    Wake(#[source] W),
}

/// How one subscription ended.
enum Ended<S: std::error::Error, W: std::error::Error> {
    /// It failed, or a wake did: subscribe again after a wait. `delivered`
    /// when it gave a frame and no wake failed, so it was healthy.
    Failed {
        reason: MailError<S, W>,
        delivered: bool,
    },
    /// Events were lost. Subscribe from the head, then wake for them.
    Lagged { delivered: bool },
}

/// Handle `agent`'s mail notices until the caller stops waiting on this.
pub(super) async fn run<S: Source, W: Wake>(source: &mut S, wake: &W, agent: &AgentId) {
    let mut after: Option<EventCursor> = None;
    // A notice whose wake has not happened yet, woken on the next
    // subscription, so it is owed even when no cursor could replay it.
    let mut owed: Option<Notice> = None;
    let mut seq: u64 = 0;
    let mut startup = true;
    let mut retry: Option<Duration> = None;
    loop {
        if let Some(wait) = retry {
            tokio::time::sleep(wait).await;
        }
        let ended = match source.subscribe(agent, after.clone()).await {
            Ok(mut feed) => {
                let mut debt = Debt {
                    owed: &mut owed,
                    seq: &mut seq,
                    startup: &mut startup,
                };
                follow(&mut feed, wake, agent, &mut after, &mut debt).await
            }
            Err(reason) => Ended::Failed {
                reason: MailError::Stream(reason),
                delivered: false,
            },
        };
        retry = match ended {
            Ended::Lagged { delivered } => {
                after = None;
                let waited = if delivered { None } else { retry };
                Some(waited.map_or(FIRST_RETRY, |wait| (wait * 2).min(LAST_RETRY)))
            }
            Ended::Failed { reason, delivered } => {
                let waited = if delivered { None } else { retry };
                if waited.is_none() {
                    super::warn("mail-unavailable", &reason.to_string());
                }
                Some(waited.map_or(FIRST_RETRY, |wait| (wait * 2).min(LAST_RETRY)))
            }
        };
    }
}

/// What the loop owes and the number its next fresh notice takes.
struct Debt<'a> {
    owed: &'a mut Option<Notice>,
    seq: &'a mut u64,
    /// Whether no subscription has delivered a frame yet.
    startup: &'a mut bool,
}

impl Debt<'_> {
    fn fresh(&mut self, id: String) -> Notice {
        *self.seq += 1;
        Notice { seq: *self.seq, id }
    }

    /// Owe the startup wake at the first frame ever delivered, keyed by its
    /// position so a later start at a newer head wakes again. Lost events
    /// owe their own wake instead.
    fn open(&mut self, frame: &StreamFrame) {
        if !std::mem::take(self.startup) {
            return;
        }
        let at = match frame {
            StreamFrame::Event(event) => &event.cursor,
            StreamFrame::Heartbeat { head_cursor } => head_cursor,
            StreamFrame::Lagged { .. } => return,
        };
        let notice = self.fresh(format!("startup:{}", at.as_str()));
        owe(self.owed, notice);
    }
}

/// Read one subscription, moving `after` past each frame it has handled.
/// What is owed is woken once the subscription has delivered its first
/// frame: only then has the host opened it at a head, so no notice committed
/// meanwhile falls between that wake and the stream. A failed wake owes the
/// newest notice, which stands for every earlier one.
async fn follow<F: Feed, W: Wake>(
    feed: &mut F,
    wake: &W,
    agent: &AgentId,
    after: &mut Option<EventCursor>,
    debt: &mut Debt<'_>,
) -> Ended<F::Error, W::Error> {
    let mut opened = false;
    loop {
        let frame = tokio::select! {
            biased;
            redrive = wake.redrive() => {
                owe(debt.owed, redrive.notice);
                if let Some(reason) = redrive.refused {
                    return Ended::Failed { reason: MailError::Wake(reason), delivered: false };
                }
                if !opened {
                    continue;
                }
                match pay(wake, agent, debt.owed).await {
                    Ok(()) => continue,
                    Err(reason) => return Ended::Failed { reason: MailError::Wake(reason), delivered: false },
                }
            }
            frame = feed.next() => frame,
        };
        let frame = match frame {
            Ok(frame) => frame,
            Err(reason) => {
                return Ended::Failed {
                    reason: MailError::Stream(reason),
                    delivered: opened,
                };
            }
        };
        let delivered = opened;
        debt.open(&frame);
        match frame {
            StreamFrame::Event(event) => {
                let called = calls(&event, agent);
                *after = Some(event.cursor);
                if called {
                    let notice = debt.fresh(event.event_id.0);
                    owe(debt.owed, notice);
                }
            }
            // The head never runs ahead of delivered events.
            StreamFrame::Heartbeat { head_cursor } => *after = Some(head_cursor),
            StreamFrame::Lagged {
                missed_through_cursor,
            } => {
                let notice = debt.fresh(format!("lagged:{}", missed_through_cursor.as_str()));
                owe(debt.owed, notice);
                return Ended::Lagged { delivered };
            }
        }
        opened = true;
        if let Err(reason) = pay(wake, agent, debt.owed).await {
            return Ended::Failed {
                reason: MailError::Wake(reason),
                delivered: false,
            };
        }
    }
}

/// Whether `event` is mail for `agent` to read: sent to it by someone else,
/// and not quietly. Mail the seat sends itself does not wake it: it is the
/// seat's own writing. Sent mail that does not name a well-formed sender, or
/// say whether it is quiet, wakes nothing and is reported.
fn calls(event: &Event, agent: &AgentId) -> bool {
    let field = |name: &str| event.payload.get(name);
    let sent = matches!(
        field("action").and_then(Value::as_str),
        Some("sent" | "work_sent")
    );
    if event.kind != EventKind::MailNotice || !sent {
        return false;
    }
    let other = field("from").and_then(|from| other_sender(from, agent));
    let quiet = field("quiet").and_then(Value::as_bool);
    let (Some(other), Some(quiet)) = (other, quiet) else {
        let detail = format!(
            "event={} names no well-formed sender or quiet flag",
            event.event_id.0
        );
        super::warn("mail-notice-malformed", &detail);
        return false;
    };
    other && !quiet
}

/// Whether `from` names a sender other than `agent`; `None` when it names
/// none: a guest alone has no id, and an unknown kind is no sender.
fn other_sender(from: &Value, agent: &AgentId) -> Option<bool> {
    let id = from
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    match from.get("kind").and_then(Value::as_str)? {
        "guest" => Some(true),
        "owner" | "remote" => id.map(|_| true),
        "agent" => id.map(|id| id != agent.0),
        _ => None,
    }
}

/// Wake for what is owed, if anything; it stays owed if the wake fails.
async fn pay<W: Wake>(
    wake: &W,
    agent: &AgentId,
    owed: &mut Option<Notice>,
) -> Result<(), W::Error> {
    if let Some(notice) = owed.as_ref() {
        wake.wake(agent, notice).await?;
        *owed = None;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
