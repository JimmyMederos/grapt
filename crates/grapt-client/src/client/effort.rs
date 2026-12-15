//! Copyright 2023-2026 SpaceXAI.
//! Apache-2.0. Modified by Grapt: typed coordinates, existing atomic route,
//! explicit unsupported-level refusal and a single launch application.
//! Launch effort shares the existing atomic model-selection route.
use super::*;

#[derive(Debug)]
pub(super) struct LaunchEffort {
    pub(super) level: String,
    pub(super) session: Option<SessionWireId>,
}

impl<C: Connection> Client<C> {
    pub fn set_launch_effort(&mut self, effort: Option<String>) {
        self.catalogs
            .set_launch_effort(effort.map(|level| LaunchEffort {
                level,
                session: None,
            }));
    }

    pub(super) fn effort_choice(
        &self,
        model: &crate::wire::ModelRow,
    ) -> Result<crate::wire::ModelRow, ClientError> {
        if model.variant.is_none() {
            if let Some(level) = self
                .catalogs
                .launch_effort()
                .map(|effort| effort.level.as_str())
                .filter(|value| *value != "default")
            {
                let effort = crate::wire::ModelVariantWireId::parse(level.to_owned())
                    .ok_or_else(|| ClientError::ReasoningEffort(level.to_owned()))?;
                return self
                    .catalogs
                    .find_model_variant(model, &effort)
                    .ok_or_else(|| ClientError::ReasoningEffort(level.to_owned()));
            }
        }
        Ok(model.clone())
    }

    pub(super) fn refresh_selected_model(
        &mut self,
        session: &SessionWireId,
    ) -> Result<(), ClientError> {
        self.catalogs.clear_model();
        let bytes = self.ingest(
            Operation::Session(SessionOperation::Get),
            Some(session),
            None,
            None,
            None,
            None,
        )?;
        self.install_session_model(&bytes)
    }

    /// Adopt the model a Session read names, as the catalog offers it, or
    /// the default when it names none.
    pub(super) fn install_session_model(&mut self, bytes: &[u8]) -> Result<(), ClientError> {
        let selected = crate::wire::decode_session_model(bytes)?;
        self.catalogs.adopt_session_model(selected);
        Ok(())
    }

    pub(super) fn apply_launch_effort(&mut self) -> Result<(), ClientError> {
        let Some(effort) = self.catalogs.launch_effort() else {
            return Ok(());
        };
        if effort
            .session
            .as_ref()
            .is_some_and(|session| self.selected.as_ref() != Some(session))
        {
            return Err(ClientError::NotOffered {
                what: "reasoning effort for another launch session",
            });
        }
        let model = self
            .catalogs
            .model()
            .cloned()
            .or_else(|| {
                effort
                    .session
                    .is_none()
                    .then(|| self.catalogs.default_model().cloned())
                    .flatten()
            })
            .ok_or(ClientError::SelectionIncomplete)?;
        let mut model = model;
        // The launch flag explicitly overrides this session's previous effort.
        model.variant = None;
        self.select_model(&model)
    }
}
