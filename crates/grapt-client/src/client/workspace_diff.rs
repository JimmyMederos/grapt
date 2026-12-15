//! One fresh snapshot of the selected backend workspace, never the TUI host.
use super::prepared::{Accepted, Done, Route, Step};
use super::*;
impl<C: Connection> Client<C> {
    pub fn workspace_diff(&self) -> Result<Option<&crate::wire::WorkspaceDiff>, &ClientError> {
        self.workspace.workspace_diff()
    }
    /// Build `/diff`'s read as a prepared step. A failure is kept as the
    /// diff's error, which the view shows; the command settles.
    pub fn prepare_workspace_diff(&mut self) -> Accepted {
        let call = (|| {
            let directory = self
                .catalogs
                .project_directory()
                .ok_or(ClientError::NoProject)?
                .to_owned();
            let route = Route {
                location: Some(&directory),
                ..Route::new(Operation::Catalog(CatalogOperation::WorkspaceDiff), None)
            };
            self.prepare_call(Step::WorkspaceDiff(self.selected.clone()), route)
        })();
        match call {
            Ok(call) => Accepted::Next(call),
            Err(error) => self.install_workspace_diff(Err(error)),
        }
    }

    /// A diff answer belongs to the Session `/diff` began in: one read after
    /// the selection moved is refused and not kept.
    pub(super) fn accept_workspace_diff(
        &mut self,
        session: Option<&SessionWireId>,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        if self.selected.as_ref() != session {
            return Err(ClientError::InvalidInput(
                "The Session changed before the workspace was read; run /diff again.",
            ));
        }
        Ok(self.install_workspace_diff(answer))
    }

    fn install_workspace_diff(&mut self, answer: Result<Vec<u8>, ClientError>) -> Accepted {
        self.workspace.set_workspace_diff(
            answer
                .and_then(|bytes| Ok(crate::wire::decode_workspace_diff(&bytes)?))
                .map(Some),
        );
        Accepted::Done(Done::Applied)
    }
}
