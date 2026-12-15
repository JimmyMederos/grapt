//! Delay a cached new conversation's write until the user sends its draft.
use super::prepared::{Accepted, Done, Made, PreparedCall, Route, SelectionStamp, Step};
use super::*;

#[derive(Debug, Default)]
pub(super) enum Draft {
    #[default]
    Inactive,
    Ready,
    Unconfirmed,
}

/// Why a draft could not open its Session yet.
#[derive(Debug, Error)]
pub enum DraftCreationError {
    #[error(
        "Session creation is unconfirmed. Draft kept; open Sessions to choose it before sending."
    )]
    Unconfirmed,
    #[error("Draft kept. Choose an agent and model after the catalog loads.")]
    SelectionIncomplete,
    #[error("{0}")]
    LaunchEffort(#[source] ClientError),
    #[error("Draft kept; session creation could not finish: {0}")]
    Creation(#[source] ClientError),
}

impl<C: Connection> Client<C> {
    /// Start a NEW session at an explicit backend directory on the independent
    /// operator lane. Poll with `poll_worktree`; never relocate a saved session.
    pub fn create_session_in(
        &mut self,
        directory: &str,
    ) -> Result<Option<Vec<String>>, ClientError> {
        if directory.is_empty() || directory.len() > 4096 || directory.chars().any(char::is_control)
        {
            return Err(ClientError::InvalidInput(
                "Use /worktree open <absolute backend checkout path>, within 4096 bytes.",
            ));
        }
        // The backend may run on another OS: validate spelling only, never
        // canonicalize or join against the TUI host's current directory.
        if !absolute_backend_directory(directory) {
            return Err(ClientError::InvalidInput(
                "/worktree open requires an absolute backend path; use the path printed by create.",
            ));
        }
        let body = self.session_create_body_in(directory)?;
        self.begin_worktree_request(Operation::Session(SessionOperation::Create), body, None)
    }

    pub(super) fn session_create_body_in(&self, directory: &str) -> Result<Vec<u8>, ClientError> {
        if !self.ready_to_chat() {
            return Err(ClientError::SelectionIncomplete);
        }
        let (Some(agent), Some(model)) = (self.catalogs.agent(), self.catalogs.model()) else {
            return Err(ClientError::SelectionIncomplete);
        };
        Ok(crate::wire::encode_session_create_choice(
            agent,
            &model.id,
            &model.provider_id,
            directory,
            model.variant.as_ref(),
        )?)
    }

    pub(super) fn select_created_session(
        &mut self,
        bytes: &[u8],
    ) -> Result<SessionWireId, ClientError> {
        let id = crate::wire::decode_session(bytes)?.id;
        self.refresh_sessions()?;
        // Creation already saved the exact current model and effort atomically.
        let effort = self.catalogs.take_launch_effort();
        let result = self.select(&id);
        self.catalogs.set_launch_effort(effort);
        result?;
        Ok(id)
    }

    pub fn create_draft_session(&mut self) -> Result<(), DraftCreationError> {
        if !self.draft_ready()? {
            return Ok(());
        }
        self.create_session()
            .map_err(DraftCreationError::Creation)?;
        self.draft_creation = Draft::Inactive;
        Ok(())
    }

    /// Build the draft's Session creation as prepared steps: the create, the
    /// Session list, then the open. Settled at once when no draft waits. A
    /// refusal before the create is the draft's notice; a step's failure is
    /// told through [`draft_unfinished`].
    pub fn prepare_draft_session(&mut self) -> Result<Accepted, DraftCreationError> {
        if !self.draft_ready()? {
            return Ok(Accepted::Done(Done::Applied));
        }
        // The draft stays ready until the creation is answered: a step the
        // host never sends leaves nothing uncertain.
        self.prepare_create_session()
            .map(Accepted::Next)
            .map_err(DraftCreationError::Creation)
    }

    /// Build `/new`: the create, the Session list, then entering the new
    /// Session with the current project, agent and model.
    pub fn prepare_create_session(&mut self) -> Result<PreparedCall, ClientError> {
        let body = self.launch_create_body()?;
        if self.worktree.creation_uncertain {
            return Err(ClientError::Worktree(self.worktree_uncertainty()));
        }
        let route = Route {
            body: Some(body),
            ..Route::new(Operation::Session(SessionOperation::Create), None)
        };
        let stamp = self.selection_stamp;
        self.prepare_call(Step::Create(stamp), route)
    }

    /// Whether the draft still needs its Session, refused with the draft's
    /// notice when it cannot be created now.
    fn draft_ready(&mut self) -> Result<bool, DraftCreationError> {
        if self.selected.is_some() || matches!(self.draft_creation, Draft::Inactive) {
            return Ok(false);
        }
        if matches!(self.draft_creation, Draft::Unconfirmed) {
            return Err(DraftCreationError::Unconfirmed);
        }
        if !self.ready_to_chat() {
            return Err(DraftCreationError::SelectionIncomplete);
        }
        // Resolve an explicit launch override against the cached offers before
        // encoding the creation. An unsupported choice keeps the draft and may
        // become available when the background catalog arrives.
        self.apply_launch_effort()
            .map_err(DraftCreationError::LaunchEffort)?;
        Ok(true)
    }

    /// Apply a creation's answer: next, the Session list. Until the
    /// open installs the Session, the creation stays unconfirmed.
    pub(super) fn accept_create(
        &mut self,
        stamp: SelectionStamp,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        // This classification belongs to the creation request itself. A failed
        // list or attachment AFTER a successful create cannot make it unsent.
        let unsent = answer.as_ref().is_err_and(definitely_unsent);
        if matches!(self.draft_creation, Draft::Ready) && !unsent {
            self.draft_creation = Draft::Unconfirmed;
        }
        let session = crate::wire::decode_session(&answer?)?.id;
        self.prepare_enter_created(&session, stamp)
    }

    /// Enter a Session the service made from the current choices, such as
    /// a fork of the selected one: the Session list, then its subagent
    /// model. The current project, agent and model are kept. It is entered
    /// only while the selection `stamp` was taken in holds; otherwise, or
    /// when a step of its entry fails, it settles as [`Done::Made`], so the
    /// made Session is always named.
    pub fn prepare_enter_created(
        &mut self,
        session: &SessionWireId,
        stamp: SelectionStamp,
    ) -> Result<Accepted, ClientError> {
        let made = Made {
            session: session.clone(),
            stamp,
        };
        if let Some(unentered) = self.moved(&made) {
            return Ok(unentered);
        }
        let route = Route::new(Operation::Session(SessionOperation::List), None);
        match self.prepare_call(Step::Created(made), route) {
            Ok(call) => Ok(Accepted::Next(call)),
            Err(error) => Ok(unentered(session, &error.to_string())),
        }
    }

    /// The settlement of a made Session whose selection moved: a Session,
    /// worktree or project chosen meanwhile, even the same one again, is
    /// never replaced, and its catalog is never overwritten.
    fn moved(&self, made: &Made) -> Option<Accepted> {
        (!self.unmoved(made.stamp))
            .then(|| unentered(&made.session, "the selection changed before it was entered"))
    }

    /// Apply the Session list read after a creation: next, its subagent
    /// model.
    pub(super) fn accept_created(
        &mut self,
        made: Made,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        if let Some(unentered) = self.moved(&made) {
            return Ok(unentered);
        }
        let listed = answer.and_then(|bytes| self.accept_sessions(&bytes));
        if let Err(error) = listed {
            return Ok(unentered(&made.session, &error.to_string()));
        }
        let session = made.session.clone();
        let route = Route::new(
            Operation::Session(SessionOperation::SubagentModelGet),
            Some(&session),
        );
        match self.prepare_call(Step::CreatedSubagents(made), route) {
            Ok(call) => Ok(Accepted::Next(call)),
            Err(error) => Ok(unentered(&session, &error.to_string())),
        }
    }

    /// Enter the created Session. Creation saved the current project, agent
    /// and model, so they are kept as they are: a saved Session's open
    /// would rebind the catalog and could drop them. The subagent model is
    /// optional: a failed read still enters, and is reported.
    pub(super) fn accept_created_subagents(
        &mut self,
        made: Made,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        if let Some(unentered) = self.moved(&made) {
            return Ok(unentered);
        }
        let session = &made.session;
        let subagents = answer.and_then(|bytes| Ok(crate::wire::decode_subagent_model(&bytes)?));
        // Entering clears the model; the creation saved exactly this one.
        let model = self.catalogs.model().cloned();
        let entered = match &subagents {
            Ok(read) => self.enter_opened(session, read.clone()),
            Err(_) => self.enter_session(session).map(|()| self.request_history()),
        };
        if self.selected.as_ref() == Some(session) {
            self.catalogs.restore_model(model);
        }
        if let Err(error) = entered {
            return Ok(unentered(session, &error.to_string()));
        }
        self.draft_creation = Draft::Inactive;
        Ok(Accepted::Done(match subagents {
            Ok(_) => Done::Applied,
            Err(error) => Done::OpenedWithoutSubagents(error.to_string()),
        }))
    }

    /// The creation body for the launch directory, or the project's own.
    pub(super) fn launch_create_body(&self) -> Result<Vec<u8>, ClientError> {
        if !self.ready_to_chat() {
            return Err(ClientError::SelectionIncomplete);
        }
        let directory = self
            .catalogs
            .creation_directory()
            .ok_or(ClientError::NoProject)?;
        self.session_create_body_in(directory)
    }

    pub(super) fn create_request(&mut self, body: Vec<u8>) -> Result<Vec<u8>, ClientError> {
        if self.worktree.creation_uncertain {
            return Err(ClientError::Worktree(self.worktree_uncertainty()));
        }
        let draft = matches!(self.draft_creation, Draft::Ready);
        if draft {
            self.draft_creation = Draft::Unconfirmed;
        }
        let result = self.ingest(
            Operation::Session(SessionOperation::Create),
            None,
            None,
            Some(body),
            None,
            None,
        );
        // This classification belongs to the creation request itself. A failed
        // list or attachment AFTER a successful create cannot make it unsent.
        if draft && result.as_ref().is_err_and(definitely_unsent) {
            self.draft_creation = Draft::Ready;
        }
        result
    }
}

pub(super) fn absolute_backend_directory(directory: &str) -> bool {
    let bytes = directory.as_bytes();
    directory.starts_with('/')
        || directory.starts_with("\\\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

/// A made Session that was not entered, and why.
fn unentered(session: &SessionWireId, why: &str) -> Accepted {
    Accepted::Done(Done::Made(session.clone(), why.into()))
}

/// The notice a draft's Session creation leaves when one of its steps fails.
pub fn draft_unfinished(error: ClientError) -> String {
    DraftCreationError::Creation(error).to_string()
}

fn definitely_unsent(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Transport(
            TransportError::NotConnected
                | TransportError::Unavailable { .. }
                | TransportError::UnavailableFraming(_)
                | TransportError::Io { .. }
                | TransportError::Http(_)
                | TransportError::Contract(_)
        )
    )
}
