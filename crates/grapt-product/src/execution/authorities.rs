use super::*;

#[derive(Debug)]
pub(crate) struct RuntimeClock(pub(crate) Arc<SystemClock>);

impl Clock for RuntimeClock {
    fn now_ms(&self) -> i64 {
        self.0.now().as_millis()
    }
}

#[derive(Debug)]
pub(crate) struct RuntimeEventIds(pub(crate) Arc<OsRandomIds>);

impl EventIds for RuntimeEventIds {
    fn mint(&self) -> EventId {
        match format!("evt_{}", self.0.mint().as_str()).parse() {
            Ok(event) => event,
            Err(_) => unreachable!("the event prefix plus a minted token is a valid EventId"),
        }
    }
}
