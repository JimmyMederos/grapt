//! The usage this device recorded, read on request and kept until the next read.
use super::prepared::{Accepted, Done, Route, Step};
use super::*;
use crate::wire::UsageDays;

impl<C: Connection> Client<C> {
    /// The last usage read: absent until one is answered, then the days or
    /// why they could not be read.
    pub fn usage_days(&self) -> Option<Result<&UsageDays, &ClientError>> {
        self.usage_days.as_ref().map(Result::as_ref)
    }

    /// Read the recorded usage off the loop: the last 26 weeks, by UTC day.
    pub fn prepare_usage_days(&mut self) -> Result<PreparedCall, ClientError> {
        self.prepare_call(Step::UsageDays, Route::new(Operation::UsageDays, None))
    }

    /// Any answer, readable or not, replaces the last one: a refusal is kept
    /// as the reason there are no days to show.
    pub(super) fn accept_usage_days(
        &mut self,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        self.usage_days =
            Some(answer.and_then(|bytes| Ok(crate::wire::decode_usage_days(&bytes)?)));
        Ok(Accepted::Done(Done::Applied))
    }
}
