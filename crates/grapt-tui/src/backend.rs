use grapt_client::{
    wire::{PermissionReplyChoice, SessionWireId},
    PermissionAsk,
};
use std::sync::mpsc::{self, Sender, SyncSender};

pub(super) mod commands;
mod diff_labels;
mod driver;
mod family;
mod first_prompt;
mod followups;
pub use family::{Context, Preview};
mod forms;
mod git_branch;
mod idle;
mod import;
mod interrupt;
mod rows;
pub(crate) mod stateengine;
mod user_shell;
#[cfg(test)]
use idle::{wait, wake_delay};
mod publish;
mod reads;
pub use publish::{heartbeat, CommandId, Handoff, Link, QuitError, QuitReply, LAG_AFTER};
mod failure;
mod view;
pub use failure::{Failure, StopError};
mod ledger;
pub use view::{Outcome, Settled, SubmissionSettlement, Submitted, Update};
mod activity;
mod sessions;
#[cfg(test)]
use activity::{selected_activity, selected_running};
#[cfg(test)]
pub(super) use reads::CatalogRefresh;
mod closing;
mod command_lane;
mod delivery;
mod pages;
mod setup;
#[cfg(test)]
pub(crate) use setup::attach_now;
mod step {
    //! The shape of a command run a step at a time: each step leaves the
    //! command's next request, or what the command settled.
    use grapt_client::{Accepted, ClientError};
    #[cfg(test)]
    use grapt_client::{Client, Done};

    /// What a command's step leaves: its next step, or what it settled.
    pub(super) enum Turn<J, O> {
        Step(J, Result<Accepted, ClientError>),
        Settle(O),
    }

    /// Run a command's steps to the end on the client's own connection, as a
    /// test exercises one without the lane.
    #[cfg(test)]
    pub(super) fn run<J, O, C: grapt_client::Connection>(
        client: &mut Client<C>,
        mut turn: Turn<J, O>,
        advance: impl Fn(J, &mut Client<C>, Result<Done, ClientError>) -> Turn<J, O>,
    ) -> O {
        loop {
            let (job, mut next) = match turn {
                Turn::Settle(settled) => return settled,
                Turn::Step(job, next) => (job, next),
            };
            let done = loop {
                match next {
                    Ok(Accepted::Next(call)) => {
                        let response = client.peer_mut().call(&call.request);
                        next = client.accept(call, response);
                    }
                    Ok(Accepted::Done(done)) => break Ok(done),
                    Err(error) => break Err(error),
                }
            };
            turn = advance(job, client, done);
        }
    }
}

#[derive(Debug)]
pub enum Command {
    Form(crate::forms::Request),
    SessionSearch(String),
    ManageSession(crate::sessions::Request),
    Submit(String),
    /// A checkpoint chooser's typed rewind, bound to the prompt it showed.
    Checkpoint(crate::checkpoints::Rewind),
    SubmitImages(crate::images::Prompt),
    Followup(crate::followups::Request),
    StartupPrompt(String),
    StartupRead,
    Retry(String),
    Select(Selection),
    Reply(PermissionAsk, PermissionReplyChoice),
    RevokeGrant(crate::grants::Request),
    /// Stops the selected Session. It carries the execution the operator saw
    /// running when they pressed the key, so a stop that lands after that
    /// execution ended cannot stop the next one; `None` stops whatever runs.
    Interrupt(Option<grapt_client::wire::ExecutionWireId>),
    /// As `Interrupt`, then resumes admitted input once the execution settles.
    InterruptAndResume(Option<grapt_client::wire::ExecutionWireId>),
    InterruptSession(grapt_client::wire::SessionWireId),
    Quit(QuitReply),
    Models,
    RefreshModels,
    /// Read the usage this device recorded, by day, for the F4 hub.
    UsageDays,
    Commands,
    Roster,
    ChooseAgent(grapt_client::wire::AgentWireId),
    Model(grapt_client::wire::ModelRow),
    Browse(grapt_client::client::HistoryMove),
    /// Refresh StateEngine or stop one of its seats, off-thread.
    StateEngine(stateengine::StateEngineRequest),
}

#[derive(Debug)]
pub struct Selection {
    pub id: SessionWireId,
}

pub use crate::ids::Agent;

pub struct Backend {
    /// Unbounded: only human-originated commands queue here. The one command
    /// the UI generates on its own, the model refresh, is a coalesced flag.
    pub commands: Sender<(CommandId, Command)>,
    pub updates: Handoff,
    pub wake: SyncSender<()>,
}

/// Why a command or quit request never reached the backend.
#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("Service worker stopped; draft kept")]
    WorkerStopped,
    #[error("A quit is already waiting for the service")]
    QuitWaiting,
}

/// Hand a human-originated command to the backend. It never waits and never
/// drops: the intake is unbounded, and its depth shows with the footer's lag.
pub fn send(backend: &Backend, command: Command) -> Result<(), SendError> {
    send_tracked(backend, command).map(|_| ())
}

/// Ask the backend to quit. Quit never queues behind other commands.
pub fn request_quit(backend: &Backend, reply: QuitReply) -> Result<(), SendError> {
    backend.updates.request_quit(reply)?;
    if let Err(mpsc::TrySendError::Disconnected(())) = backend.wake.try_send(()) {
        return Err(SendError::WorkerStopped);
    }
    Ok(())
}

/// As `send`, returning the identity minted for the command, by which its
/// results are matched when they come back.
pub fn send_tracked(backend: &Backend, command: Command) -> Result<CommandId, SendError> {
    backend.updates.handed();
    let (id, command) = backend.updates.envelope(command);
    if backend.commands.send((id, command)).is_err() {
        backend.updates.received();
        return Err(SendError::WorkerStopped);
    }
    let _ = backend.wake.try_send(());
    Ok(id)
}

impl Backend {
    /// Take the pending view, waking the backend to build the next one.
    pub fn take_update(&self) -> Option<Result<Update, Failure>> {
        let taken = self.updates.take();
        if taken.is_some() {
            let _ = self.wake.try_send(());
        }
        taken
    }
}

#[cfg(test)]
mod tests;
