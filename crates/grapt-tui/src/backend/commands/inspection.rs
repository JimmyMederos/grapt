//! Composer commands that only read the service: `/status`, `/diff`,
//! `/context` and `/export`. Each is planned when it is typed and read on the
//! command lane, a step at a time, so the protocol loop keeps publishing; its
//! completion settles when the last read is answered.
use super::{export, Completion, View};
use crate::backend::step::Turn;
use grapt_client::{view, Accepted, Client, ClientError, Connection, Done};

/// What a planned inspection reads.
#[derive(Debug)]
pub enum Read {
    Status,
    Diff,
    Context,
    Export(export::Target),
}

/// An inspection on the lane, and the completion it settles.
#[derive(Debug)]
pub(in crate::backend) struct Inspection {
    read: Read,
    done: Completion,
}

/// Start the read `done` was planned with; settled at once when it needs
/// none or cannot start.
pub(in crate::backend) fn begin<C: Connection>(
    client: &mut Client<C>,
    mut done: Completion,
) -> Turn<Inspection, Completion> {
    let Some(read) = done.read.take() else {
        return Turn::Settle(done);
    };
    let first = match &read {
        Read::Status => client.prepare_status(),
        Read::Diff => Ok(client.prepare_workspace_diff()),
        Read::Context => client.prepare_instruction_context().map(Accepted::Next),
        Read::Export(_) => client.prepare_export().map(Accepted::Next),
    };
    Turn::Step(Inspection { read, done }, first)
}

impl Inspection {
    /// Every inspection settles once its read is answered.
    pub(in crate::backend) fn advance<C: Connection>(
        self,
        client: &Client<C>,
        result: Result<Done, ClientError>,
    ) -> Turn<Self, Completion> {
        let Self { read, mut done } = self;
        match (read, result) {
            // Status and diff keep a failed read as their own error, shown
            // in their views.
            (Read::Status, Ok(_)) => shown(&mut done, View::Status),
            (Read::Diff, Ok(_)) => {
                shown(
                    &mut done,
                    View::Text(view::workspace_diff_lines(client, 120)),
                );
            }
            (Read::Context, Ok(Done::Context(lines))) => shown(&mut done, View::Text(lines)),
            // The file is written only while the exported Session is still
            // the one selected.
            (Read::Export(_), Ok(Done::Exported(history)))
                if client.selected() != Some(&history.session) =>
            {
                export::refused(
                    &mut done,
                    "the Session changed during the export; no file written",
                );
            }
            (Read::Export(target), Ok(Done::Exported(history))) => {
                target.publish(&history, &mut done);
            }
            (Read::Export(_), Err(error)) => export::refused(&mut done, &error.to_string()),
            (_, Ok(_)) => {
                done.notice = "The read settled without its result; run the command again.".into();
            }
            (_, Err(error)) => done.notice = error.to_string(),
        }
        if !done.consume && done.view.is_none() {
            done.view = Some(View::Notice(done.notice.clone()));
        }
        Turn::Settle(done)
    }
}

fn shown(done: &mut Completion, view: View) {
    done.view = Some(view);
    done.consume = true;
}
