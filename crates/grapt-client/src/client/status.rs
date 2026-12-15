//! Fresh account metadata; usage remains owned by the session projection.
use super::prepared::{Accepted, Done, Route, Step};
use super::*;

impl<C: Connection> Client<C> {
    pub fn status_account(&self) -> Result<Option<&str>, &ClientError> {
        self.workspace.status_account()
    }

    /// Build `/status`'s reads as prepared steps: the selected Session's
    /// model, then the provider account. Each failure is kept as the
    /// account's error, which the status view shows; the command settles.
    pub fn prepare_status(&mut self) -> Result<Accepted, ClientError> {
        self.request_repository_status();
        match self.selected.clone() {
            Some(session) => {
                let route = Route::new(Operation::Session(SessionOperation::Get), Some(&session));
                self.prepare_call(Step::StatusModel(session.clone()), route)
                    .map(Accepted::Next)
            }
            None => Ok(self.prepare_status_account(None)),
        }
    }

    /// A Session's model is adopted only while that Session is selected.
    pub(super) fn accept_status_model(
        &mut self,
        session: &SessionWireId,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        status_for(self.selected.as_ref(), Some(session))?;
        Ok(
            match answer.and_then(|bytes| self.install_session_model(&bytes)) {
                Ok(()) => self.prepare_status_account(Some(session.clone())),
                Err(error) => self.status_failed(error),
            },
        )
    }

    pub(super) fn accept_status_account(
        &mut self,
        session: Option<&SessionWireId>,
        provider: &crate::wire::ProviderWireId,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        status_for(self.selected.as_ref(), session)?;
        self.workspace.set_status_account(
            answer.and_then(|bytes| Ok(crate::wire::decode_provider_account(&bytes, provider)?)),
        );
        Ok(Accepted::Done(Done::Applied))
    }

    /// The provider account read, for the project and the chosen model,
    /// bound to `session`, the Session `/status` began in.
    fn prepare_status_account(&mut self, session: Option<SessionWireId>) -> Accepted {
        let call = (|| {
            let directory = self
                .catalogs
                .project_directory()
                .ok_or(ClientError::NoProject)?
                .to_owned();
            let provider = self
                .catalogs
                .model()
                .ok_or(ClientError::SelectionIncomplete)?
                .provider_id
                .clone();
            let route = Route {
                location: Some(&directory),
                ..Route::new(Operation::Catalog(CatalogOperation::ProviderList), None)
            };
            self.prepare_call(Step::StatusAccount(session, provider), route)
        })();
        match call {
            Ok(call) => Accepted::Next(call),
            Err(error) => self.status_failed(error),
        }
    }

    fn status_failed(&mut self, error: ClientError) -> Accepted {
        self.workspace.set_status_account(Err(error));
        Accepted::Done(Done::Applied)
    }
}

/// A status answer belongs to the Session `/status` began in: one read
/// after the selection moved is refused, and nothing it carries is kept.
fn status_for(
    selected: Option<&SessionWireId>,
    session: Option<&SessionWireId>,
) -> Result<(), ClientError> {
    if selected == session {
        Ok(())
    } else {
        Err(ClientError::InvalidInput(
            "The Session changed before its status was read; run /status again.",
        ))
    }
}
