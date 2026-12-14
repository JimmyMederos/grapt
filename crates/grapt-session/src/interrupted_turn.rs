//! A turn a service stop cut short, and whether the service may continue it.
//!
//! The record is the durable answer to "was this stop the user's decision or
//! the service's?" so that a later service can act on it without the process
//! that wrote it.
//!
//! It is one durable notice kind, so its record lives with the notice reader
//! (`crate::notice`) that folds it.
pub use crate::notice::interrupted_turn::{
    interrupted_turns, pending_resume, record_interrupted_turn, InterruptedTurn, Resume, StoppedBy,
};
#[cfg(test)]
mod tests;
