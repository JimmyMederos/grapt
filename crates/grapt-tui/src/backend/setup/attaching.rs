//! Startup attachment run a step at a time on the command lane: the
//! launcher's saved directory and Session, or the directory draft when there
//! is none. Every step is a read, so a quit stops it before the next one.
use crate::backend::step::Turn;
use crate::launch::Readiness;
use grapt_client::{wire::SessionWireId, Accepted, Client, ClientError, Connection, Done};

/// What startup attaches: the launcher's Session, and the directory it was
/// saved in.
#[derive(Debug, Clone, Default)]
pub(in crate::backend) struct Plan {
    pub session: Option<SessionWireId>,
    pub saved_directory: Option<String>,
}

/// What a startup attachment settled: the launch's readiness, or why it
/// paused.
pub(in crate::backend) type Attached = Result<Readiness, ClientError>;

#[derive(Debug)]
enum Stage {
    /// The saved directory is checked against the launcher's first.
    SavedDirectory(SessionWireId, String),
    Projects,
    /// The Session list, then the launcher's Session or the directory draft.
    Sessions(Option<SessionWireId>),
    Open(SessionWireId),
    Forms,
}

/// A startup attachment between its steps.
#[derive(Debug)]
pub(in crate::backend) struct Attaching {
    stage: Stage,
}

/// Start attaching `plan`; settled at once when its first step cannot start.
pub(in crate::backend) fn begin<C: Connection>(
    client: &mut Client<C>,
    plan: Plan,
) -> Turn<Attaching, Attached> {
    let stage = match plan {
        Plan {
            session: Some(session),
            saved_directory: Some(directory),
        } => Stage::SavedDirectory(session, directory),
        Plan {
            session: Some(session),
            saved_directory: None,
        } => Stage::Sessions(Some(session)),
        Plan { session: None, .. } => Stage::Projects,
    };
    Attaching { stage }.request(client)
}

impl Attaching {
    fn request<C: Connection>(self, client: &mut Client<C>) -> Turn<Self, Attached> {
        let first = match &self.stage {
            Stage::SavedDirectory(session, directory) => {
                client.prepare_saved_directory(session, directory)
            }
            Stage::Projects => client.prepare_projects_refresh(),
            Stage::Sessions(_) => client.prepare_sessions_refresh(),
            Stage::Open(session) => client.prepare_launch_open(session),
            Stage::Forms => return Turn::Step(self, client.prepare_forms_refresh()),
        };
        Turn::Step(self, first.map(Accepted::Next))
    }

    /// Go on to the next step once this one settled, or settle the launch.
    pub(in crate::backend) fn advance<C: Connection>(
        self,
        client: &mut Client<C>,
        done: Result<Done, ClientError>,
    ) -> Turn<Self, Attached> {
        if let Err(error) = done {
            return Turn::Settle(Err(error));
        }
        let stage = match self.stage {
            Stage::SavedDirectory(session, _) => Stage::Sessions(Some(session)),
            Stage::Projects => Stage::Sessions(None),
            Stage::Sessions(Some(session)) => Stage::Open(session),
            Stage::Sessions(None) => return Turn::Settle(directory_draft(client)),
            Stage::Open(_) => Stage::Forms,
            Stage::Forms => return Turn::Settle(Ok(crate::launch::readiness(client))),
        };
        Self { stage }.request(client)
    }
}

/// Open the launch directory's draft. The directory is explicit; agent and
/// model choice stays with the user, and the draft creates no Session.
fn directory_draft<C: Connection>(client: &mut Client<C>) -> Attached {
    client.begin_directory_draft()?;
    Ok(if client.catalog_pending() {
        Readiness::Loading
    } else {
        Readiness::Manual
    })
}

/// Run a startup attachment to the end on the client's own connection.
#[cfg(test)]
pub(crate) fn attach_now<C: Connection>(
    client: &mut Client<C>,
    session: Option<&SessionWireId>,
) -> Attached {
    let plan = Plan {
        session: session.cloned(),
        saved_directory: None,
    };
    let first = begin(client, plan);
    crate::backend::step::run(client, first, |attaching, client, done| {
        attaching.advance(client, done)
    })
}
