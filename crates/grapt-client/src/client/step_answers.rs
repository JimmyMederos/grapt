//! A prepared step's answer, handed to the module that owns the step. This
//! dispatch sits above those modules, so each depends on the prepared-step
//! types and builder but never on another one's answers.
use super::prepared::{Accepted, Done, PreparedCall, Step};
use super::{offloop, Client, ClientError, Connection};
use crate::transport::{TransportError, WireResponse};

impl<C: Connection> Client<C> {
    /// Apply a step's answer: the command's next step, or what it settled.
    /// An answer from a service refused since the step was built is not
    /// applied.
    pub fn accept(
        &mut self,
        call: PreparedCall,
        response: Result<WireResponse, TransportError>,
    ) -> Result<Accepted, ClientError> {
        self.refused()?;
        let PreparedCall {
            operation, step, ..
        } = call;
        let answer = response
            .map_err(ClientError::from)
            .and_then(|response| self.accept_response(operation, response));
        if answer.is_ok() && offloop::acknowledges(operation) {
            self.acknowledged = self.acknowledged.wrapping_add(1);
        }
        match step {
            Step::Reply(reply) => self.accept_reply(reply, answer),
            Step::Open(open) => self.accept_open(*open, answer),
            Step::Browse(browse) => self.accept_browse(browse, answer),
            Step::Agent(agent, stamp) => self.accept_agent((agent, stamp), answer),
            Step::Model(model, stamp) => self.accept_model((*model, stamp), answer),
            Step::Search => self.accept_search(answer),
            Step::Rename => answer.map(|_| Accepted::Done(Done::Applied)),
            Step::Delete(session) => answer.map(|_| {
                self.forget_session(&session);
                Accepted::Done(Done::Applied)
            }),
            Step::Sessions => self
                .accept_sessions(&answer?)
                .map(|()| Accepted::Done(Done::Applied)),
            Step::Projects => self
                .accept_projects(&answer?)
                .map(|()| Accepted::Done(Done::Applied)),
            Step::SavedDirectory(directory) => self
                .accept_directory(&answer?, &directory)
                .map(|()| Accepted::Done(Done::Applied)),
            Step::Form(form) => self.accept_form(form, answer),
            Step::Revoke(revoke) => self.accept_revoke(revoke, answer),
            Step::Grants(session, stamp) => self.accept_grants((session, stamp), answer),
            Step::Permissions => {
                self.accept_permissions(answer?)?;
                // An older periodic snapshot must not undo this fresher read.
                self.acknowledged = self.acknowledged.wrapping_add(1);
                Ok(Accepted::Done(Done::Applied))
            }
            Step::SessionForms(session, hints) => {
                self.accept_forms_refresh(&session, hints, answer)
            }
            Step::Prompt(prompt) => self.accept_prompt(*prompt, answer),
            Step::Confirm(confirm) => self.accept_confirm(*confirm, answer),
            Step::Create(origin) => self.accept_create(origin, answer),
            Step::Created(made) => self.accept_created(made, answer),
            Step::CreatedSubagents(made) => self.accept_created_subagents(made, answer),
            Step::StatusModel(session) => self.accept_status_model(&session, answer),
            Step::StatusAccount(session, provider) => {
                self.accept_status_account(session.as_ref(), &provider, answer)
            }
            Step::WorkspaceDiff(session) => self.accept_workspace_diff(session.as_ref(), answer),
            Step::UsageDays => self.accept_usage_days(answer),
            Step::Context(session) => self.accept_context(&session, answer),
            Step::Export(reading) => self.accept_export(*reading, answer),
            Step::Compact => Self::accept_compact(answer),
            Step::Reconcile => Self::accept_reconcile(answer),
            Step::RewindPreview(session, stamp, shown) => {
                self.accept_rewind_preview((session, stamp, shown), answer)
            }
            Step::Rewind(cut) => self.accept_rewind(*cut, answer),
            Step::ForkPreview(parent, stamp) => self.accept_fork_preview((parent, stamp), answer),
            Step::Fork(branch) => self.accept_fork(*branch, answer),
            Step::UndoPreview(session, stamp, direction) => {
                self.accept_undo_preview((session, stamp, direction), answer)
            }
            Step::Undo(restore) => self.accept_undo(*restore, answer),
            Step::PresetSelect(read, preset) => self.accept_preset_select((&read, preset), answer),
            Step::PresetRead(read) => self.accept_preset_read(&read, answer),
            Step::SandboxPreview(session, stamp) => {
                self.accept_sandbox_preview((session, stamp), answer)
            }
            Step::SandboxCreate => Self::accept_sandbox_create(answer),
            Step::McpContent(content) => self.accept_mcp_content(*content, answer),
        }
    }
}
