//! Long answers a client is still reading, a part at a time. Each part names
//! the next once: its token is spent by asking, and by time, by its Session's
//! detach, or by newer answers needing the room.

use std::collections::VecDeque;
use std::time::Duration;

use grapt_types::SessionId;
use serde_json::Value;
use tokio::time::Instant;

use super::answer::{fitting, part, MAX_ANSWER_BYTES};
use crate::acp::session_state::Attachment;

/// How long a client has to ask for the next part.
const PART_ALLOWANCE: Duration = Duration::from_secs(60);

/// What may be held at once.
#[derive(Debug, Clone, Copy)]
struct Bound {
    answers: usize,
    bytes: usize,
}

/// For one Session, which holds at least one answer of any size the client
/// reads, and for every Session of the connection.
const SESSION: Bound = Bound {
    answers: 8,
    bytes: MAX_ANSWER_BYTES,
};
const CONNECTION: Bound = Bound {
    answers: 32,
    bytes: 64 * 1_024 * 1_024,
};

#[derive(Debug)]
struct Rest {
    token: String,
    /// The attachment it was asked for under, and the only one it is for.
    owner: Attachment,
    status: u16,
    text: String,
    /// How much of `text` the client was already given.
    given: usize,
    until: Instant,
}

impl Rest {
    /// The part after what was given, and whether another follows it.
    fn give(&mut self, room: usize) -> (Value, bool) {
        let rest = self.text.get(self.given..).unwrap_or_default();
        let envelope = part(self.status, "", Some(&self.token)).to_string().len();
        let given = fitting(rest, room.saturating_sub(envelope));
        let more = given.len() < rest.len();
        let value = part(self.status, given, more.then_some(self.token.as_str()));
        self.given = self.given.saturating_add(given.len());
        (value, more)
    }
}

/// Oldest first.
#[derive(Debug, Default)]
pub(in crate::acp) struct Held(VecDeque<Rest>);

impl Held {
    /// Give the first part of `text`, holding the rest under `token`. `None`
    /// when `text` is past what one Session may hold.
    pub(in crate::acp) fn begin(
        &mut self,
        owner: Attachment,
        status: u16,
        text: String,
        token: String,
        room: usize,
    ) -> Option<Value> {
        let rest = Rest {
            token,
            owner,
            status,
            text,
            given: 0,
            until: Instant::now(),
        };
        (rest.text.len() <= SESSION.bytes).then(|| self.give(rest, room))
    }

    /// Spend `token` for the part it names, holding what is left under `after`.
    /// An attachment that is not `current` any more is given nothing.
    pub(in crate::acp) fn next(
        &mut self,
        token: &str,
        after: String,
        room: usize,
        current: impl FnOnce(&Attachment) -> bool,
    ) -> Option<Value> {
        self.sweep();
        let at = self.0.iter().position(|rest| rest.token == token)?;
        let mut rest = self.0.remove(at)?;
        if !current(&rest.owner) {
            return None;
        }
        rest.token = after;
        Some(self.give(rest, room))
    }

    pub(super) fn forget(&mut self, session: &SessionId) {
        self.0.retain(|rest| &rest.owner.session != session);
        self.sweep();
    }

    fn give(&mut self, mut rest: Rest, room: usize) -> Value {
        self.sweep();
        let (value, more) = rest.give(room);
        if more {
            rest.until = Instant::now() + PART_ALLOWANCE;
            self.make_room(Some(&rest.owner.session), SESSION, rest.text.len());
            self.make_room(None, CONNECTION, rest.text.len());
            self.0.push_back(rest);
        }
        value
    }

    fn sweep(&mut self) {
        let now = Instant::now();
        self.0.retain(|rest| now < rest.until);
    }

    /// Drop the oldest answers, of `session` when one is given, until `bytes`
    /// more fit within `bound`.
    fn make_room(&mut self, session: Option<&SessionId>, bound: Bound, bytes: usize) {
        let counted = |rest: &Rest| session.is_none_or(|session| &rest.owner.session == session);
        loop {
            let (answers, held) = self
                .0
                .iter()
                .filter(|rest| counted(rest))
                .fold((0usize, bytes), |(answers, held), rest| {
                    (answers + 1, held.saturating_add(rest.text.len()))
                });
            if answers < bound.answers && held <= bound.bytes {
                return;
            }
            let Some(oldest) = self.0.iter().position(counted) else {
                return;
            };
            self.0.remove(oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;
    const ROOM: usize = 1_024;

    fn owner(session: &str) -> Result<Attachment, Box<dyn std::error::Error>> {
        Ok(Attachment {
            session: session.parse()?,
            generation: 1,
        })
    }

    fn next(held: &mut Held, token: &str, after: &str) -> Option<Value> {
        held.next(token, after.into(), ROOM, |_| true)
    }

    fn begin(held: &mut Held, session: &str, token: &str, bytes: usize) -> TestResult {
        let text = "x".repeat(bytes);
        let first = held.begin(owner(session)?, 200, text, token.to_owned(), ROOM);
        assert!(first.is_some_and(|part| part["next"] == token), "{token}");
        Ok(())
    }

    fn holds(held: &Held, token: &str) -> bool {
        held.0.iter().any(|rest| rest.token == token)
    }

    #[tokio::test(start_paused = true)]
    async fn parts_join_to_the_whole_and_each_token_is_spent_once() -> TestResult {
        let text = serde_json::json!({"text": "é\n\"漢🦀\u{1}".repeat(900)}).to_string();
        let mut held = Held::default();
        let mut part = held
            .begin(owner("ses_a")?, 409, text.clone(), "t0".into(), ROOM)
            .ok_or("not held")?;
        let mut joined = String::new();
        for ordinal in 1.. {
            assert!(part.to_string().len() <= ROOM, "{part}");
            assert_eq!(part["status"], 409);
            joined.push_str(part["part"].as_str().ok_or("no part")?);
            let Some(token) = part["next"].as_str().map(str::to_owned) else {
                break;
            };
            // The allowance is for each part, not for the whole answer.
            tokio::time::advance(PART_ALLOWANCE - Duration::from_secs(1)).await;
            let given = next(&mut held, &token, &format!("t{ordinal}"));
            part = given.ok_or("the next part is gone")?;
            assert!(next(&mut held, &token, "again").is_none());
        }
        assert_eq!(joined, text);
        assert!(held.0.is_empty(), "a finished answer is still held");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_ends_with_its_allowance_and_with_its_session() -> TestResult {
        let mut held = Held::default();
        begin(&mut held, "ses_a", "a", ROOM * 2)?;
        tokio::time::advance(PART_ALLOWANCE).await;
        assert!(next(&mut held, "a", "a1").is_none());
        assert!(held.0.is_empty(), "an expired answer is still held");
        begin(&mut held, "ses_a", "b", ROOM * 2)?;
        begin(&mut held, "ses_b", "c", ROOM * 2)?;
        held.forget(&"ses_a".parse()?);
        assert!(next(&mut held, "b", "b1").is_none());
        assert!(next(&mut held, "c", "c1").is_some());
        Ok(())
    }

    /// A token is for the attachment it was given to, whatever else of the
    /// same Session is attached by the time it is used.
    #[test]
    fn another_attachment_of_its_session_spends_a_token_for_nothing() -> TestResult {
        let mut held = Held::default();
        for (generation, given) in [(2, false), (1, true)] {
            begin(&mut held, "ses_a", "a", ROOM * 2)?;
            let attached = Attachment {
                generation,
                ..owner("ses_a")?
            };
            let part = held.next("a", "a1".into(), ROOM, |owner| owner == &attached);
            assert_eq!(part.is_some(), given, "{generation}");
            assert!(!holds(&held, "a"), "{generation}: the token is still good");
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn what_is_held_is_bounded_per_session_and_in_all() -> TestResult {
        let mut held = Held::default();
        for ordinal in 0..=SESSION.answers {
            begin(&mut held, "ses_a", &format!("a{ordinal}"), ROOM * 2)?;
        }
        assert_eq!(held.0.len(), SESSION.answers);
        assert!(!holds(&held, "a0") && holds(&held, "a1"), "not the oldest");
        // One Session's answers never cost another's while the whole has room.
        begin(&mut held, "ses_b", "b", SESSION.bytes)?;
        assert_eq!(held.0.len(), SESSION.answers + 1);
        begin(&mut held, "ses_b", "b1", ROOM * 2)?;
        assert!(!holds(&held, "b") && holds(&held, "b1") && holds(&held, "a1"));
        for ordinal in 0..CONNECTION.answers {
            let (session, token) = (format!("ses_c{ordinal}"), format!("c{ordinal}"));
            begin(&mut held, &session, &token, ROOM * 2)?;
        }
        assert_eq!(held.0.len(), CONNECTION.answers);
        for (session, token) in [("ses_d", "d"), ("ses_e", "e"), ("ses_f", "f")] {
            begin(&mut held, session, token, SESSION.bytes)?;
        }
        let bytes: usize = held.0.iter().map(|rest| rest.text.len()).sum();
        assert!(bytes <= CONNECTION.bytes && holds(&held, "f"), "{bytes}");
        let past = "x".repeat(SESSION.bytes + 1);
        let refused = held.begin(owner("ses_g")?, 200, past, "g".into(), ROOM);
        assert!(refused.is_none() && holds(&held, "f"));
        Ok(())
    }
}
