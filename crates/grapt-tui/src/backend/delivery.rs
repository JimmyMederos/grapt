//! A prompt's delivery and an exact retry, run on the command lane, with the
//! draft Session a first prompt creates and the queued follow-ups it sends.
//! The open requests are re-read at the submission boundary before the
//! prompt is sent, so a form settled elsewhere never leaves a stale block; a
//! lost answer leaves the prompt held under its identity until a read
//! confirms it.
use super::{commands::Completion, step::Turn, CommandId};
use grapt_api::wire::PromptInputFileAttachmentDto;
use grapt_client::{
    wire::{SessionWireId, SubmissionOrigin},
    Accepted, Client, ClientError, Connection, Done, SelectionStamp,
};

/// A prompt bound for one Session, and the command that started it.
#[derive(Debug)]
pub(super) struct Delivery {
    pub(super) session: SessionWireId,
    /// The selection the prompt was bound in; a later one, even of the same
    /// Session again, keeps it unsent.
    stamp: SelectionStamp,
    pub(super) prompt: String,
    /// The composer command the prompt came from, settled with it.
    pub(super) command: Option<Completion>,
    pub(super) startup: bool,
    pub(super) files: Vec<PromptInputFileAttachmentDto>,
    pub(super) image: bool,
    pub(super) origin: CommandId,
}

impl Delivery {
    /// A prompt bound for `session`, carrying every file the composer command
    /// it came from prepared, so none is lost however long it waits.
    pub(super) fn new(
        (session, stamp): (SessionWireId, SelectionStamp),
        prompt: String,
        command: Option<Completion>,
        startup: bool,
        mut files: Vec<PromptInputFileAttachmentDto>,
        (image, origin): (bool, CommandId),
    ) -> Self {
        if let Some(done) = &command {
            files.extend_from_slice(&done.prepared_files);
        }
        Self {
            session,
            stamp,
            prompt,
            command,
            startup,
            files,
            image,
            origin,
        }
    }

    /// Whether the selection the prompt was bound in still holds.
    pub(super) fn current<C: Connection>(&self, client: &Client<C>) -> bool {
        client.selected() == Some(&self.session) && client.selection_stamp() == self.stamp
    }

    /// The draft text a refusal hands back, bound to the Session this
    /// delivery targeted, and whether a human wrote it.
    pub(super) fn refused(self) -> (CommandId, super::Submitted) {
        let human = !self.startup;
        let text = self.command.map_or(self.prompt, |done| done.text);
        (
            self.origin,
            (
                text,
                super::SubmissionSettlement::Refused(Some(self.session)),
                human,
            ),
        )
    }
}

/// What a delivery settled.
#[derive(Debug)]
pub(super) struct Delivered {
    pub(super) delivery: Delivery,
    pub(super) result: Result<(), ClientError>,
}

/// An exact retry on the lane, and what it settled.
#[derive(Debug)]
pub(super) struct Retry {
    pub(super) origin: CommandId,
    pub(super) session: Option<SessionWireId>,
    pub(super) text: String,
    /// Whether the composer may be cleared, once the retry settles.
    pub(super) result: Result<bool, ClientError>,
}

/// Where a delivery stands: which request its next answer settles.
#[derive(Debug)]
enum Phase {
    Permissions,
    /// Forms, and how many times they have been read.
    Forms(u8),
    Prompt,
}

#[derive(Debug)]
pub(super) struct Flow {
    delivery: Delivery,
    phase: Phase,
}

/// Start a delivery. Explicit launch intent must be confirmed first.
pub(super) fn begin<C: Connection>(
    client: &mut Client<C>,
    delivery: Delivery,
) -> Turn<Flow, Delivered> {
    if !delivery.current(client) {
        return settle(delivery, Err(session_changed()));
    }
    match client.launch_preset_ready() {
        Ok(true) => {}
        Ok(false) => {
            let error = ClientError::Preset("Preparing launch permissions; draft kept".into());
            return settle(delivery, Err(error));
        }
        Err(error) => return settle(delivery, Err(error)),
    }
    let next = client.prepare_permissions_refresh().map(Accepted::Next);
    Turn::Step(
        Flow {
            delivery,
            phase: Phase::Permissions,
        },
        next,
    )
}

impl Flow {
    /// Whether the prompt is still being checked, before it is sent. Once
    /// it is sent, every later step confirms it.
    pub(super) fn checking(&self) -> bool {
        matches!(self.phase, Phase::Permissions | Phase::Forms(_))
    }

    /// Re-read permissions, then forms; send the prompt only if no request
    /// is open and no question arrived since its forms were read. Until the
    /// prompt is sent, a moved selection keeps it unsent; once it is sent,
    /// its outcome is the service's, whatever is selected by then.
    pub(super) fn advance<C: Connection>(
        self,
        client: &mut Client<C>,
        done: Result<Done, ClientError>,
    ) -> Turn<Self, Delivered> {
        let Self { delivery, phase } = self;
        let reads = match phase {
            Phase::Prompt => return settle(delivery, done.map(drop)),
            Phase::Permissions => 0,
            Phase::Forms(reads) => reads,
        };
        if let Err(error) = done {
            return settle(delivery, Err(error));
        }
        if client.selected() != Some(&delivery.session) {
            return settle(delivery, Err(session_changed()));
        }
        let (phase, next) = match phase {
            Phase::Permissions => (Phase::Forms(1), client.prepare_forms_refresh()),
            Phase::Forms(_) if client.session_forms_pending() && reads >= FORM_READS => {
                return settle(delivery, Err(questions_changing()));
            }
            Phase::Forms(_) if client.session_forms_pending() => {
                (Phase::Forms(reads + 1), client.prepare_forms_refresh())
            }
            Phase::Forms(_) if crate::launch::protected(client) => {
                return settle(delivery, Err(ClientError::SelectionIncomplete));
            }
            Phase::Forms(_) | Phase::Prompt => {
                let origin = if delivery.startup {
                    SubmissionOrigin::SeatStartup
                } else {
                    SubmissionOrigin::Composer
                };
                let next = client.prepare_prompt(
                    &delivery.session,
                    &delivery.prompt,
                    &delivery.files,
                    origin,
                );
                (Phase::Prompt, next)
            }
        };
        Turn::Step(Self { delivery, phase }, next)
    }
}

/// The most form reads one delivery makes while questions keep arriving.
const FORM_READS: u8 = 3;

fn questions_changing() -> ClientError {
    ClientError::InvalidInput("Questions changed while the prompt was checked; draft kept")
}

/// A delivery is bound to the Session it was written for: if the selection
/// moved, the prompt is kept unsent rather than sent to another Session.
fn session_changed() -> ClientError {
    ClientError::InvalidInput("Session changed; prompt kept unsent")
}

fn settle(delivery: Delivery, result: Result<(), ClientError>) -> Turn<Flow, Delivered> {
    Turn::Settle(Delivered { delivery, result })
}

impl Retry {
    /// Start retrying the selected Session's held prompt.
    pub(super) fn begin<C: Connection>(
        client: &mut Client<C>,
        origin: CommandId,
        text: String,
    ) -> (Self, Result<Accepted, ClientError>) {
        let next = client.prepare_retry(&text);
        let retry = Self {
            origin,
            session: client.selected().cloned(),
            text,
            result: Ok(false),
        };
        (retry, next)
    }

    pub(super) fn settle(self, done: Result<Done, ClientError>) -> Self {
        let result = match done {
            Ok(Done::Retried(clear)) => Ok(clear),
            Ok(_) => Err(ClientError::InvalidInput(
                "The retry settled without its outcome; Alt+R checks it again.",
            )),
            Err(error) => Err(error),
        };
        Self { result, ..self }
    }
}

/// A prompt waiting for the draft's Session to be created on the lane, and
/// the command that started it.
#[derive(Debug)]
pub(super) struct Draft {
    /// The Session selected when the prompt was staged; none while its
    /// draft still needs one.
    pub(super) session: Option<SessionWireId>,
    /// The selection the prompt was staged in; a later one, even of the
    /// same Session again, keeps it unsent.
    stamp: SelectionStamp,
    pub(super) prompt: String,
    pub(super) command: Option<Completion>,
    pub(super) startup: bool,
    pub(super) files: Vec<PromptInputFileAttachmentDto>,
    pub(super) image: bool,
    pub(super) origin: CommandId,
}

impl Draft {
    /// A prompt staged now, bound to the selection it was staged in.
    pub(super) fn new<C: Connection>(
        client: &Client<C>,
        prompt: String,
        command: Option<Completion>,
        startup: bool,
        files: Vec<PromptInputFileAttachmentDto>,
        (image, origin): (bool, CommandId),
    ) -> Self {
        Self {
            session: client.selected().cloned(),
            stamp: client.selection_stamp(),
            prompt,
            command,
            startup,
            files,
            image,
            origin,
        }
    }

    /// Start creating the draft's Session: settled at once when it already
    /// has one, or when it cannot be created now. A prompt staged for one
    /// Session is never sent to another: if the selection moved while it
    /// waited, it is kept unsent.
    pub(super) fn begin<C: Connection>(self, client: &mut Client<C>) -> Turn<Self, Drafted> {
        if client.selected() != self.session.as_ref() || client.selection_stamp() != self.stamp {
            return Turn::Settle(Drafted {
                draft: self,
                result: Err(DraftError::SessionChanged(session_changed())),
            });
        }
        match client.prepare_draft_session() {
            Ok(next) => Turn::Step(self, Ok(next)),
            Err(notice) => Turn::Settle(Drafted {
                draft: self,
                result: Err(notice.into()),
            }),
        }
    }

    pub(super) fn settle(self, done: Result<Done, ClientError>) -> Drafted {
        let result = match done {
            // The Session exists but was not entered: the prompt is kept.
            Ok(Done::Made(session, why)) => Err(DraftError::NotEntered { session, why }),
            Ok(_) => Ok(()),
            Err(error) => Err(grapt_client::client::DraftCreationError::Creation(error).into()),
        };
        Drafted {
            draft: self,
            result,
        }
    }

    /// The prompt, bound for the Session its draft now has.
    pub(super) fn bound(self, session: SessionWireId, stamp: SelectionStamp) -> Delivery {
        let Self {
            session: _,
            stamp: _,
            prompt,
            command,
            startup,
            files,
            image,
            origin,
        } = self;
        Delivery::new(
            (session, stamp),
            prompt,
            command,
            startup,
            files,
            (image, origin),
        )
    }
}

/// Why a draft's Session creation left its prompt unsent.
#[derive(Debug, thiserror::Error)]
pub(super) enum DraftError {
    #[error("{0}")]
    SessionChanged(#[source] ClientError),
    #[error("{0}")]
    Creation(#[from] grapt_client::client::DraftCreationError),
    #[error("Draft kept; Session {} was created but not entered ({why}). Open it from Sessions.", grapt_client::wire::Spelled::spelled(.session))]
    NotEntered { session: SessionWireId, why: String },
}

/// What the draft's Session creation settled: the notice of a refusal.
#[derive(Debug)]
pub(super) struct Drafted {
    pub(super) draft: Draft,
    pub(super) result: Result<(), DraftError>,
}

/// A queued follow-up sent on the lane, and what it settled.
#[derive(Debug)]
pub(super) struct Followup {
    pub(super) origin: CommandId,
    pub(super) session: SessionWireId,
    pub(super) result: Result<(), ClientError>,
}

impl Followup {
    /// Start sending a queued follow-up to its Session.
    pub(super) fn begin<C: Connection>(
        client: &mut Client<C>,
        origin: CommandId,
        request: &crate::followups::Request,
    ) -> (Self, Result<Accepted, ClientError>) {
        let next = client.prepare_prompt(
            &request.session,
            &request.text,
            &request.files,
            SubmissionOrigin::Followup,
        );
        let followup = Self {
            origin,
            session: request.session.clone(),
            result: Ok(()),
        };
        (followup, next)
    }

    pub(super) fn settle(self, done: Result<Done, ClientError>) -> Self {
        Self {
            result: done.map(drop),
            ..self
        }
    }
}

/// Everything submitted on the lane that settled, for the submission holders.
#[derive(Debug, Default)]
pub(super) struct Submitted {
    pub(super) drafts: Vec<Drafted>,
    /// MCP content requests whose Session is ready, to send on the operator
    /// connection.
    pub(super) operator: Vec<(CommandId, Completion)>,
    pub(super) deliveries: Vec<Delivered>,
    pub(super) retries: Vec<Retry>,
    pub(super) followups: Vec<Followup>,
    /// A startup attachment that settled.
    pub(super) startup: Option<super::setup::Attached>,
}
