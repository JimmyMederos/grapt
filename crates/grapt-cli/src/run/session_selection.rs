//! Choose a usable resume target without confusing unreadable with absent.
use super::RunError;
use super::{OutputReceipt, Runner};
use crate::ApiClient;
use crate::{ApiClientError, SessionSelector};
use grapt_types::{ProjectId, SessionId};
use std::collections::BTreeSet;

/// At most 10,000 rows with ordinary 50-row pages; exhaustion is a refusal,
/// never evidence that no session exists.
const MAX_SELECTION_PAGES: u16 = 200;

async fn newest_for_project(
    client: &ApiClient,
    project: Option<&ProjectId>,
) -> Result<SessionId, RunError> {
    let mut unreadable = false;
    let mut seen = BTreeSet::new();
    let mut page = client.top_level_sessions().await?;
    for page_number in 0..MAX_SELECTION_PAGES {
        let rows = page.data().get().as_slice();
        for session in rows.iter().filter(|session| {
            project.is_none_or(|project| session.project_id().get().as_inner() == project)
        }) {
            if session.metadata_status().as_present().is_none() {
                return Ok(session.id().get().as_inner().clone());
            }
            unreadable = true;
        }
        let Some(next) = page.cursor().get().next().as_value() else {
            return Err(if unreadable {
                RunError::SessionMetadataUnavailable
            } else {
                RunError::NoSession
            });
        };
        // A page can be empty and still continue: the server skipped rows
        // it could not list. Repeated cursors and the page cap bound this.
        if !seen.insert(next.as_str().to_owned()) || page_number + 1 == MAX_SELECTION_PAGES {
            return Err(RunError::SessionSelectionIncomplete);
        }
        page = client.top_level_sessions_at(next.as_str()).await?;
    }
    Err(RunError::SessionSelectionIncomplete)
}

impl Runner {
    pub async fn select_session(
        &self,
        selector: SessionSelector,
        output: OutputReceipt,
    ) -> Result<(SessionId, u32), RunError> {
        self.select_for_run(selector, output).await
    }

    /// Selects a run's Session as the TypeScript `run` did (session-target.ts):
    /// a resume with nothing to resume starts a new Session, and `--fork` forks
    /// the selected Session and runs in the child. A new Session is never forked.
    pub(super) async fn select_for_run(
        &self,
        selector: SessionSelector,
        output: OutputReceipt,
    ) -> Result<(SessionId, u32), RunError> {
        if self.input_id.is_some() && (!matches!(selector, SessionSelector::Id { .. }) || self.fork)
        {
            return Err(RunError::Execution(
                crate::CommandError::InputIdTarget.to_string(),
            ));
        }
        if !self.selection.is_empty() && (!matches!(selector, SessionSelector::New) || self.fork) {
            return Err(RunError::WorkingDirectory(
                crate::CommandError::SelectionTarget.to_string(),
            ));
        }
        if self.worktree.is_some()
            && (!matches!(selector, SessionSelector::New)
                || self.fork
                || self.client.endpoint().mode() == crate::client::ClientMode::RemoteTls)
        {
            return Err(RunError::WorkingDirectory(
                "a worktree requires a new session on a local service".into(),
            ));
        }
        if matches!(selector, SessionSelector::New) {
            return super::location::create(self).await;
        }
        let scope = match &selector {
            SessionSelector::ResumeLast { project } => project.clone(),
            _ => None,
        };
        let (session, attempts) = match self.select(selector, output).await {
            Err(RunError::NoSession) => {
                return match scope {
                    None => super::location::create(self).await,
                    Some(project) => self
                        .create_in_project(&project)
                        .await
                        .map(|session| (session, 1)),
                };
            }
            selected => selected?,
        };
        if !self.fork {
            return Ok((session, attempts));
        }
        let forked = self
            .client
            .fork_session(&session)
            .await
            .map_err(|source| RunError::Fork {
                session: session.clone(),
                source,
            })?;
        Ok((forked.data().get().id().get().as_inner().clone(), attempts))
    }

    /// A new Session placed in `project`'s worktree: `--project` scopes an
    /// empty resume as it scopes `-s`. An unknown project starts nothing.
    async fn create_in_project(&self, project: &ProjectId) -> Result<SessionId, RunError> {
        let projects = self.client.projects().await?;
        let Some(worktree) = projects
            .as_inner()
            .as_slice()
            .iter()
            .find(|known| known.id().get().as_inner() == project)
            .map(|known| known.worktree().get().clone())
        else {
            if projects.as_inner().as_slice().is_empty() {
                if let Ok(probe) = "ses_probe".parse::<SessionId>() {
                    if let Err(ApiClientError::ProviderSetup) =
                        self.client.session_active(&probe).await
                    {
                        return Err(ApiClientError::ProviderSetup.into());
                    }
                }
            }
            return Err(RunError::NoSession);
        };
        let created = self.client.create_session_at(worktree).await?;
        let data = created.data().get();
        let session = data.id().get().as_inner().clone();
        let found = data.project_id().get().as_inner().clone();
        if &found != project {
            return Err(RunError::WrongProject {
                session,
                requested: project.clone(),
                found,
            });
        }
        Ok(session)
    }

    pub(super) async fn select(
        &self,
        selector: SessionSelector,
        output: OutputReceipt,
    ) -> Result<(SessionId, u32), RunError> {
        match selector {
            SessionSelector::Id { session, project } => {
                if let Some(requested) = project {
                    let response = self.client.session(&session).await?;
                    let found = response.data().get().project_id().get().as_inner().clone();
                    if found != requested {
                        return Err(RunError::WrongProject {
                            session,
                            requested,
                            found,
                        });
                    }
                }
                Ok((session, 1))
            }
            SessionSelector::New => {
                let response = self.client.create_session().await?;
                Ok((response.data().get().id().get().as_inner().clone(), 1))
            }
            SessionSelector::ResumeLast { project } => {
                let mut attempts = 0_u32;
                loop {
                    attempts = attempts.saturating_add(1);
                    match newest_for_project(&self.client, project.as_ref()).await {
                        Ok(session) => return Ok((session, attempts)),
                        Err(RunError::Api(
                            ApiClientError::Transport(_) | ApiClientError::Local(_),
                        )) if self.retry_gate().allows(output.visible, attempts, true) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }
    }
}
