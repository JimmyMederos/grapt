//! The advisory `session.progress` frame of a Session whose provider is at work
//! without a public delta to show it.
use super::*;
use grapt_api::wire::SessionProgressData;

/// Minimum interval between the frames of one attempt.
const INTERVAL_MS: i64 = 10_000;

/// Publish the frame, unless `last` says one went out within the interval.
/// It never touches `session.status` or the store, and is never hydrated on
/// reconnect.
pub(crate) fn pulse(
    hub: &DogfoodEventHub,
    (ids, clock): (&dyn IdAuthority, &dyn ClockAuthority),
    session: &SessionId,
    last: &mut Option<i64>,
) {
    let now = clock.now().as_millis();
    if last.is_some_and(|last| now.saturating_sub(last) < INTERVAL_MS) {
        return;
    }
    let (Some(id), Ok(created), Some(session)) = (
        WireId::parse(format!("evt_{}", ids.mint().as_str())),
        FiniteF64::try_new(now as f64),
        WireId::parse(session.as_str().to_owned()),
    ) else {
        return;
    };
    let data = SessionProgressData {
        session_id: session,
    };
    let event = DogfoodEvent::SessionProgress(LiveEvent::new(id, created, data));
    if hub.publish(&event).is_ok() {
        *last = Some(now);
    }
}
