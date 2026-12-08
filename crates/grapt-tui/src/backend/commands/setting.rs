//! Slash commands that change or read a Session setting: `/model`,
//! `/effort`, `/permissions` and `/sandbox`. Each is planned when it is
//! typed and run on the command lane a step at a time, so the protocol loop
//! keeps publishing; its completion settles when the last step is answered.
//! Each command's own module parses it and renders its result.
use super::{permissions, sandbox, selection, Completion, Effect, View};
use crate::backend::step::Turn;
use grapt_client::{
    preset::Preset, wire::ModelRow, Accepted, Client, ClientError, Connection, Done,
};

/// What a planned setting command does.
#[derive(Debug)]
pub enum Setting {
    /// Choose an offered model and effort.
    Model(Box<ModelRow>),
    /// Select a permission preset, or read the effective policy and grants.
    Permissions(Option<Preset>),
    /// Preview the missing worktree-config file, or create it as consented.
    Sandbox { create: bool },
}

/// A setting command on the lane, and the completion it settles. Every
/// write is bound in the client to the selection its step was built in.
#[derive(Debug)]
pub(in crate::backend) struct Applying {
    stage: Stage,
    done: Completion,
}

/// Where a setting command stands: the step whose answer comes next.
#[derive(Debug)]
enum Stage {
    Model(Box<ModelRow>),
    /// The draft's Session, created before the permission policy is used.
    Draft(Option<Preset>),
    /// The preset selection.
    Select,
    /// The effective policy, read back after a confirmed selection or
    /// without one.
    Readback {
        selected: bool,
    },
    /// The grant list, read after the effective policy.
    Grants,
    Sandbox {
        create: bool,
    },
}

/// Start the setting `done` was planned with; settled at once when it has
/// none or cannot start.
pub(in crate::backend) fn begin<C: Connection>(
    client: &mut Client<C>,
    mut done: Completion,
) -> Turn<Applying, Completion> {
    let Some(setting) = done.setting.take() else {
        return Turn::Settle(done);
    };
    let (stage, first) = match setting {
        Setting::Model(row) => {
            let first = client.prepare_model(&row);
            (Stage::Model(row), first)
        }
        // Settings need an ordinary Session: a waiting draft gets one first.
        Setting::Permissions(preset) => match client.prepare_draft_session() {
            Ok(first) => (Stage::Draft(preset), Ok(first)),
            Err(refusal) => {
                permissions::refuse(&mut done, refusal.to_string());
                return Turn::Settle(done);
            }
        },
        Setting::Sandbox { create } => {
            let first = if create {
                client.prepare_sandbox_worktree_config_create()
            } else {
                client.prepare_sandbox_worktree_config_preview()
            };
            (Stage::Sandbox { create }, first.map(Accepted::Next))
        }
    };
    Turn::Step(Applying { stage, done }, first)
}

impl Applying {
    /// Settle the step's answer into the completion, or go on to the
    /// setting's next step.
    pub(in crate::backend) fn advance<C: Connection>(
        self,
        client: &mut Client<C>,
        result: Result<Done, ClientError>,
    ) -> Turn<Self, Completion> {
        let Self { stage, mut done } = self;
        let next = match (stage, result) {
            (Stage::Draft(_), Ok(Done::Made(session, why))) => {
                done.made_unentered(&session, &why);
                done.notice = format!("{} No permission setting changed.", done.notice);
                None
            }
            (Stage::Draft(preset), Ok(_)) => {
                // The command settles in the Session the draft entered, if
                // it made one.
                done.session = client.selected().cloned();
                let stage = match preset {
                    Some(_) => Stage::Select,
                    None => Stage::Readback { selected: false },
                };
                let first = client.prepare_permission_preset(preset);
                Some((stage, first.map(Accepted::Next)))
            }
            (Stage::Draft(_), Err(error)) => {
                permissions::refuse(&mut done, grapt_client::client::draft_unfinished(error));
                None
            }
            (Stage::Select, Ok(_)) => {
                let readback = client.prepare_permission_preset(None);
                Some((
                    Stage::Readback { selected: true },
                    readback.map(Accepted::Next),
                ))
            }
            (Stage::Readback { selected: false }, Ok(_)) => Some((
                Stage::Grants,
                client.prepare_grants_refresh().map(Accepted::Next),
            )),
            (Stage::Readback { selected: true }, Ok(_)) => {
                permissions::selected(client, &mut done);
                None
            }
            // A confirmed selection stays reported, even when its readback
            // is stopped or fails.
            (Stage::Readback { selected: true }, Err(error)) => {
                permissions::unread(&mut done, &error);
                None
            }
            (Stage::Select | Stage::Readback { selected: false }, Err(error)) => {
                permissions::unavailable(&mut done, &error);
                None
            }
            // A failed grant read is recorded with the inventory and shown
            // in the pane's rows.
            (Stage::Grants, _) => {
                permissions::inspected(client, &mut done);
                None
            }
            (Stage::Model(row), Ok(_)) => {
                done.consume = true;
                done.effect = Effect::Applied;
                done.notice = selection::chosen(&row);
                None
            }
            (Stage::Model(_), Err(error)) => {
                done.notice = error.to_string();
                None
            }
            (Stage::Sandbox { create }, result) => {
                let result = match result {
                    Ok(Done::Sandbox(reply)) => Ok(*reply),
                    Ok(_) => Err(ClientError::InvalidInput(
                        "The sandbox request settled without its result; inspect it before any new attempt.",
                    )),
                    Err(error) => Err(error),
                };
                sandbox::shown(client, create, result, &mut done);
                None
            }
        };
        match next {
            Some((stage, next)) => Turn::Step(Self { stage, done }, next),
            None => {
                if !done.consume && done.view.is_none() && done.notice != "Connected" {
                    done.view = Some(View::Notice(done.notice.clone()));
                }
                Turn::Settle(done)
            }
        }
    }
}
