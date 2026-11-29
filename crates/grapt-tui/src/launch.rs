//! One startup intent.
// Copyright 2025 OpenAI. Modified for Grapt's exact-session client and R editor.

use grapt_client::{wire::SessionWireId, Client, ClientError, Connection};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Connecting,
    Paused,
    Unresolved,
    Loading,
    #[default]
    Ready,
    Manual,
}

impl Readiness {
    pub fn can_submit(self) -> bool {
        matches!(self, Self::Ready | Self::Manual)
    }

    pub fn attached(self) -> bool {
        matches!(
            self,
            Self::Ready | Self::Manual | Self::Loading | Self::Unresolved
        )
    }
}

#[derive(Default)]
pub struct Launch {
    pub readiness: Readiness,
    pub(crate) intent: Option<String>,
    pub(crate) painted: bool,
}

impl Launch {
    pub fn start(&mut self, text: Option<String>) {
        self.painted = false;
        self.intent = text;
        self.readiness = Readiness::Connecting;
    }

    pub fn has_intent(&self) -> bool {
        self.intent.is_some()
    }

    pub fn waiting_to_send(&self) -> bool {
        self.readiness == Readiness::Ready && self.intent.is_some()
    }

    pub fn painted(&mut self) {
        self.painted = true;
    }

    pub fn cancel(&mut self) {
        self.intent = None;
    }

    pub fn update(&mut self, readiness: Readiness) {
        self.readiness = readiness;
        if readiness == Readiness::Manual {
            self.cancel();
        }
    }
}

/// Attach the existing Session and apply an explicit effort override once.
/// Retrying never reprovisions a Session, submits a prompt or replays a tool.
pub fn attach<C: Connection>(
    client: &mut Client<C>,
    session: &SessionWireId,
) -> Result<Readiness, ClientError> {
    client.refresh_sessions()?;
    client.attach_launch_session(session)?;
    // Selecting the Session reads its snapshot once the stream proves itself;
    // until then readiness is Loading. Submission still rechecks requests at
    // its existing boundary.
    client.refresh_forms()?;
    Ok(readiness(client))
}

/// Choices load on the shared catalog lane, and an attached Session's open
/// requests arrive with its snapshot; optional Git metadata does not gate input.
pub fn readiness<C: Connection>(client: &Client<C>) -> Readiness {
    if client.catalog_pending() || awaiting_snapshot(client) {
        Readiness::Loading
    } else if client.catalog_validated() && client.ready_to_chat() && !protected(client) {
        Readiness::Ready
    } else {
        Readiness::Manual
    }
}

/// A selected Session whose own snapshot has not installed yet: its pending
/// permissions and forms are not known, so nothing may count as unprotected.
fn awaiting_snapshot<C: Connection>(client: &Client<C>) -> bool {
    client.selected().is_some() && !client.selected_snapshot_installed()
}

pub fn protected<C: Connection>(client: &Client<C>) -> bool {
    client.permissions().iter().any(|ask| ask.live) || !client.forms().is_empty()
}

/// Recheck outstanding requests at the submission boundary. A form settled
/// elsewhere must not leave R holding a stale permanent submission block.
/// A prompt the command lane sends makes the same checks as prepared steps.
pub fn submit<C: Connection>(client: &mut Client<C>, text: &str) -> Result<(), ClientError> {
    if !client.launch_preset_ready()? {
        return Err(ClientError::Preset(
            "Preparing launch permissions; draft kept".into(),
        ));
    }
    client.refresh_permissions()?;
    client.refresh_forms()?;
    if protected(client) {
        return Err(ClientError::SelectionIncomplete);
    }
    client.submit_prompt(text)
}

#[cfg(test)]
mod tests;
