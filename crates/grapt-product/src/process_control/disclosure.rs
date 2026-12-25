//! What process containment cannot promise on this host, and which Sessions
//! have been told so.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use grapt_types::SessionId;

use super::lock;

/// The Sessions remembered at most. One forgotten for others is told again.
const TOLD_SESSIONS: usize = 1_024;

/// Sessions that were told, so that not every command's output says it again.
#[derive(Default)]
pub(crate) struct ToldSessions(Mutex<VecDeque<SessionId>>);

impl ToldSessions {
    /// Whether `session` still had to be told. From now on it has been.
    fn tell(&self, session: &SessionId) -> bool {
        let mut told = lock(&self.0);
        if told.contains(session) {
            return false;
        }
        if told.len() == TOLD_SESSIONS {
            told.pop_front();
        }
        told.push_back(session.clone());
        true
    }

    pub(crate) fn forget(&self, session: &SessionId) {
        lock(&self.0).retain(|told| told != session);
    }
}

/// The Session whose model reads a command's output.
pub(crate) struct Reader {
    told: Arc<ToldSessions>,
    session: SessionId,
}

impl Reader {
    pub(crate) fn new(told: &Arc<ToldSessions>, session: &SessionId) -> Self {
        Self {
            told: Arc::clone(told),
            session: session.clone(),
        }
    }
}

/// What a command held by `mechanism` still has to say to its `reader`; all of
/// it where no Session reads the output.
pub(crate) fn unsaid(
    mechanism: processkit::Mechanism,
    reader: Option<&Reader>,
) -> Option<&'static str> {
    containment_notice(mechanism)
        .filter(|_| reader.is_none_or(|reader| reader.told.tell(&reader.session)))
}

/// What process containment cannot promise on this host, said rather than assumed.
pub(crate) fn containment_notice(mechanism: processkit::Mechanism) -> Option<&'static str> {
    match mechanism {
        processkit::Mechanism::ProcessGroup => Some(
            "this host has no cgroup containment; processes that leave the command's process group (setsid, daemons) may outlive it",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_is_told_once_until_it_closes_and_few_are_remembered(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let group = processkit::Mechanism::ProcessGroup;
        let told = Arc::new(ToldSessions::default());
        let (one, two) = ("ses_one".parse()?, "ses_two".parse()?);
        let (first, second) = (Reader::new(&told, &one), Reader::new(&told, &two));
        // Commands of one Session run at once; exactly one says it.
        let said = std::thread::scope(|scope| {
            let calls: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| unsaid(group, Some(&first)).is_some()))
                .collect();
            calls
                .into_iter()
                .filter_map(|call| call.join().ok())
                .filter(|said| *said)
                .count()
        });
        assert_eq!(said, 1);
        assert!(unsaid(processkit::Mechanism::CgroupV2, Some(&second)).is_none());
        assert!(unsaid(group, Some(&second)).is_some());
        assert!(unsaid(group, None).is_some() && unsaid(group, None).is_some());
        told.forget(&one);
        assert!(told.tell(&one) && !told.tell(&two));
        for n in 0..TOLD_SESSIONS {
            told.tell(&format!("ses_later{n}").parse()?);
        }
        assert_eq!(lock(&told.0).len(), TOLD_SESSIONS);
        Ok(())
    }
}
