//! A bounded, cancellable hold of periodic or command HTTP answers.
use grapt_client::{
    CatalogOperation, FormOperation, Operation, PermissionOperation, SessionOperation,
};
use std::sync::{Condvar, Mutex};
use std::time::Duration;
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Default)]
struct State {
    held: Vec<Operation>,
    /// The held operations an answer is waiting on.
    waiting: Vec<Operation>,
    blocked: bool,
    allow_expired: bool,
    /// Operations whose next answer is dropped after the service applied it.
    dropped: Vec<Operation>,
    /// Operations whose next request is refused with a 503, never applied.
    refused: Vec<Operation>,
    /// Refusals the client read to the end and closed.
    refusals_read: usize,
    /// Every request the service received, by operation and path.
    seen: Vec<(Operation, String)>,
    calls: [usize; 17],
}
#[derive(Default)]
pub(super) struct Gate {
    state: Mutex<State>,
    changed: Condvar,
}
fn index(operation: Operation) -> Option<usize> {
    match operation {
        Operation::Permission(PermissionOperation::RequestList) => Some(0),
        Operation::Session(SessionOperation::List) => Some(1),
        Operation::Form(FormOperation::SessionList) => Some(2),
        Operation::Form(FormOperation::RequestList) => Some(3),
        Operation::Permission(PermissionOperation::SessionReply) => Some(4),
        Operation::Session(SessionOperation::Get) => Some(5),
        Operation::Session(SessionOperation::Interrupt) => Some(6),
        Operation::Session(SessionOperation::MessageList) => Some(7),
        Operation::Session(SessionOperation::AgentSelect) => Some(8),
        Operation::Session(SessionOperation::ModelSelect) => Some(9),
        Operation::Session(SessionOperation::Rename) => Some(10),
        Operation::Form(FormOperation::SessionState) => Some(11),
        Operation::Permission(PermissionOperation::SandboxGrantRevoke) => Some(12),
        Operation::Session(SessionOperation::Prompt) => Some(13),
        Operation::Catalog(CatalogOperation::WorkspaceDiff) => Some(14),
        Operation::Session(SessionOperation::Rewind) => Some(15),
        Operation::Session(SessionOperation::SubagentModelGet) => Some(16),
        _ => None,
    }
}
impl Gate {
    pub fn hold(&self, operation: Operation) -> Result {
        let mut state = self.state.lock().map_err(|_| "gate lock")?;
        assert!(!state.held.contains(&operation));
        if state.held.is_empty() {
            state.blocked = false;
        }
        state.held.push(operation);
        Ok(())
    }
    /// Apply `operation`'s next request but drop its answer, as a connection
    /// lost after the service accepted it.
    pub fn drop_next(&self, operation: Operation) -> Result {
        self.state
            .lock()
            .map_err(|_| "gate lock")?
            .dropped
            .push(operation);
        Ok(())
    }
    pub fn dropping(&self, operation: Operation) -> Result<bool> {
        let mut state = self.state.lock().map_err(|_| "gate lock")?;
        let at = state
            .dropped
            .iter()
            .position(|dropped| *dropped == operation);
        Ok(at.map(|at| state.dropped.remove(at)).is_some())
    }
    /// Refuse `operation`'s next request with a 503 before the service sees it.
    pub fn refuse_next(&self, operation: Operation) -> Result {
        self.state
            .lock()
            .map_err(|_| "gate lock")?
            .refused
            .push(operation);
        Ok(())
    }
    pub fn refusing(&self, operation: Operation) -> Result<bool> {
        let mut state = self.state.lock().map_err(|_| "gate lock")?;
        let at = state
            .refused
            .iter()
            .position(|refused| *refused == operation);
        Ok(at.map(|at| state.refused.remove(at)).is_some())
    }
    pub fn refusal_read(&self) -> Result {
        self.state.lock().map_err(|_| "gate lock")?.refusals_read += 1;
        Ok(())
    }
    pub fn refusals_read(&self) -> Result<usize> {
        Ok(self.state.lock().map_err(|_| "gate lock")?.refusals_read)
    }
    pub fn saw(&self, operation: Operation, path: &str) -> Result {
        let mut state = self.state.lock().map_err(|_| "gate lock")?;
        if state.seen.len() < 4096 {
            state.seen.push((operation, path.to_owned()));
        }
        Ok(())
    }
    /// Whether the service received a request `accept` matches.
    pub fn requested(&self, accept: impl Fn(Operation, &str) -> bool) -> Result<bool> {
        let state = self.state.lock().map_err(|_| "gate lock")?;
        Ok(state
            .seen
            .iter()
            .any(|(operation, path)| accept(*operation, path)))
    }
    pub fn permit_timed_out_answer(&self) -> Result {
        self.state.lock().map_err(|_| "gate lock")?.allow_expired = true;
        Ok(())
    }
    pub fn blocked(&self) -> bool {
        match self.state.lock() {
            Ok(state) => state.blocked,
            Err(error) => panic!("gate lock poisoned: {error}"),
        }
    }
    /// Whether an answer to `operation` is being held.
    pub fn waiting(&self, operation: Operation) -> bool {
        match self.state.lock() {
            Ok(state) => state.waiting.contains(&operation),
            Err(error) => panic!("gate lock poisoned: {error}"),
        }
    }
    /// Let `operation`'s answers through, keeping the other holds.
    pub fn release_only(&self, operation: Operation) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(error) => panic!("gate lock poisoned: {error}"),
        };
        state.held.retain(|held| *held != operation);
        self.changed.notify_all();
    }
    pub fn release(&self) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(error) => panic!("gate lock poisoned: {error}"),
        };
        state.held.clear();
        state.blocked = false;
        self.changed.notify_all();
    }
    pub fn calls(&self, operation: Operation) -> Result<usize> {
        let index = index(operation).ok_or("periodic operation")?;
        Ok(self.state.lock().map_err(|_| "gate lock")?.calls[index])
    }
    pub fn answer(&self, operation: Operation) -> Result<bool> {
        let began = tokio::time::Instant::now();
        let Some(index) = index(operation) else {
            return Ok(false);
        };
        let mut state = self.state.lock().map_err(|_| "gate lock")?;
        state.calls[index] += 1;
        if !state.held.contains(&operation) {
            return Ok(false);
        }
        state.blocked = true;
        state.waiting.push(operation);
        self.changed.notify_all();
        let (mut state, timeout) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(10), |state| {
                state.held.contains(&operation)
            })
            .map_err(|_| "gate wait")?;
        if let Some(at) = state.waiting.iter().position(|held| *held == operation) {
            state.waiting.remove(at);
        }
        if timeout.timed_out() && state.held.contains(&operation) {
            return Err("HTTP answer hold exceeded its bound".into());
        }
        Ok(state.allow_expired && began.elapsed() >= Duration::from_secs(5))
    }
}
