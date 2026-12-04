//! The seat's inbound side: StateEngine's mail notices for the seat's agent,
//! each turned into a wake of the Grapt Sessions bound to it.
//!
//! The subscription resumes after the last notice it handled, so a dropped
//! connection or a restarted host neither repeats nor skips one. A notice
//! whose wake fails is owed: once a subscription is open again, after a wait
//! that grows with each failure until a subscription runs healthy, it is
//! woken after that subscription's first frame. A wake refused or left owed
//! after it was scheduled is owed the same way. Only the newest notice is
//! ever owed. A stream that reports lost events starts again from the host's
//! head and, once that stream has delivered a frame, wakes the Sessions
//! once, since a lost notice cannot be told apart. Stopping the seat ends
//! this at once, wherever it is waiting.
use std::time::Duration;

use grapt_stateengine_ipc::{AgentId, EventCursor, EventKind, StreamFrame};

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
    ) -> Result<Self::Feed, String>;
}

/// One open subscription.
pub(super) trait Feed {
    async fn next(&mut self) -> Result<StreamFrame, String>;
}

/// What a notice does: wake the Sessions bound to the seat.
pub(super) trait Wake {
    /// Wake for `notice`; the same notice keys the same wake.
    async fn wake(&self, agent: &AgentId, notice: &Notice) -> Result<(), String>;
    /// The next wake owed after an earlier one was refused, or settled with
    /// a later notice still owed to it.
    async fn redrive(&self) -> Redrive;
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Redrive {
    /// The notice to wake for.
    pub(super) notice: Notice,
    /// Why the earlier wake did not happen; `None` when it did, but a later
    /// notice is still owed.
    pub(super) refused: Option<String>,
}

/// How one subscription ended.
enum Ended {
    /// It failed, or a wake did: subscribe again after a wait. `delivered`
    /// when it gave a frame and no wake failed, so it was healthy.
    Failed { reason: String, delivered: bool },
    /// Events were lost. Subscribe from the head, then wake for them.
    Lagged,
}

/// Handle `agent`'s mail notices until the caller stops waiting on this.
pub(super) async fn run<S: Source, W: Wake>(source: &mut S, wake: &W, agent: &AgentId) {
    let mut after: Option<EventCursor> = None;
    // A notice whose wake has not happened yet, woken on the next
    // subscription, so it is owed even when no cursor could replay it.
    let mut owed: Option<Notice> = None;
    let mut seq: u64 = 0;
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
                };
                follow(&mut feed, wake, agent, &mut after, &mut debt).await
            }
            Err(reason) => Ended::Failed {
                reason,
                delivered: false,
            },
        };
        retry = match ended {
            Ended::Lagged => {
                after = None;
                None
            }
            Ended::Failed { reason, delivered } => {
                let waited = if delivered { None } else { retry };
                if waited.is_none() {
                    super::warn("mail-unavailable", &reason);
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
}

impl Debt<'_> {
    fn fresh(&mut self, id: String) -> Notice {
        *self.seq += 1;
        Notice { seq: *self.seq, id }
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
) -> Ended {
    let mut opened = false;
    loop {
        let frame = tokio::select! {
            biased;
            redrive = wake.redrive() => {
                owe(debt.owed, redrive.notice);
                if let Some(reason) = redrive.refused {
                    return Ended::Failed { reason, delivered: false };
                }
                if !opened {
                    continue;
                }
                match pay(wake, agent, debt.owed).await {
                    Ok(()) => continue,
                    Err(reason) => return Ended::Failed { reason, delivered: false },
                }
            }
            frame = feed.next() => frame,
        };
        let frame = match frame {
            Ok(frame) => frame,
            Err(reason) => {
                return Ended::Failed {
                    reason,
                    delivered: opened,
                }
            }
        };
        opened = true;
        match frame {
            StreamFrame::Event(event) => {
                *after = Some(event.cursor);
                if event.kind == EventKind::MailNotice {
                    let notice = debt.fresh(event.event_id.0);
                    if let Err(reason) = wake.wake(agent, &notice).await {
                        owe(debt.owed, notice);
                        return Ended::Failed {
                            reason,
                            delivered: false,
                        };
                    }
                }
            }
            // The head never runs ahead of delivered events.
            StreamFrame::Heartbeat { head_cursor } => *after = Some(head_cursor),
            StreamFrame::Lagged {
                missed_through_cursor,
            } => {
                let notice = debt.fresh(format!("lagged:{}", missed_through_cursor.as_str()));
                owe(debt.owed, notice);
                return Ended::Lagged;
            }
        }
        if let Err(reason) = pay(wake, agent, debt.owed).await {
            return Ended::Failed {
                reason,
                delivered: false,
            };
        }
    }
}

/// Wake for what is owed, if anything; it stays owed if the wake fails.
async fn pay<W: Wake>(wake: &W, agent: &AgentId, owed: &mut Option<Notice>) -> Result<(), String> {
    if let Some(notice) = owed.as_ref() {
        wake.wake(agent, notice).await?;
        *owed = None;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
