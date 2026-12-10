//! A `!command` waits for its command to end on a worker of its own, never on
//! the command lane, so a permission reply for that same command, a stop, and
//! reads all keep moving. One runs at a time; its row reaches the transcript
//! through the Session's durable history.
use crate::bridge::Bridge;
use grapt_client::{wire::SessionWireId, Bounds, Client, ClientError};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};

struct Running {
    session: SessionWireId,
    command: String,
    result: Receiver<Result<(), ClientError>>,
}

#[derive(Default)]
pub(super) struct Shells {
    running: Option<Running>,
}

impl Shells {
    /// Whether a command runs in `session`: a stop key aims at it.
    pub(super) fn running_in(&self, session: Option<&SessionWireId>) -> bool {
        self.session()
            .is_some_and(|running| Some(running) == session)
    }

    /// The Session a command runs in, wherever the selection is now.
    pub(super) fn session(&self) -> Option<&SessionWireId> {
        self.running.as_ref().map(|running| &running.session)
    }

    /// Start `command` in `session`; the notice says it runs or why not.
    pub(super) fn start(
        &mut self,
        client: &mut Client<Bridge>,
        (session, command): (SessionWireId, String),
        wake: &SyncSender<()>,
    ) -> Result<String, ClientError> {
        if self.running.is_some() {
            return Err(ClientError::InvalidInput(
                "Another !command is running; wait for it, or press Esc to stop it.",
            ));
        }
        let peer = client.peer_mut().shell_peer()?;
        let (sender, result) = mpsc::sync_channel(1);
        let wake = wake.clone();
        let (target, text) = (session.clone(), command.clone());
        std::thread::Builder::new()
            .name("tui-user-shell".into())
            .spawn(move || {
                let _wake = super::interrupt::CompletionWake(wake);
                let outcome = peer.verify().map_err(ClientError::from).and_then(|peer| {
                    Client::new(peer, Bounds::PRODUCTION).run_session_shell(&target, &text)
                });
                let _ = sender.try_send(outcome);
            })
            .map_err(|_| {
                ClientError::InvalidInput("The !command worker could not start; retry.")
            })?;
        let notice = format!("Running !{command} · Esc stops it");
        self.running = Some(Running {
            session,
            command,
            result,
        });
        Ok(notice)
    }

    /// The finished command's notice, once it has ended.
    pub(super) fn advance(&mut self) -> Option<String> {
        let running = self.running.as_ref()?;
        let outcome = match running.result.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(ClientError::InvalidInput(
                "The !command worker ended without a result; check the transcript before rerunning.",
            )),
        };
        let command = self.running.take()?.command;
        Some(match outcome {
            Ok(()) => format!("!{command} finished; its output is in the transcript."),
            Err(error) => format!("!{command}: {error}"),
        })
    }
}
