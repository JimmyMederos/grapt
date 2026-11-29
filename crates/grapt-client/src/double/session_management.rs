//! Session management responses share the double’s existing session owner.
use super::{ContractDouble, Fault};
use crate::{
    contract::Operation,
    transport::{TransportError, WireRequest, WireResponse},
    wire::Spelled,
};

impl ContractDouble {
    pub(super) fn delete_session(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let removed = Self::session_of(request.path()).and_then(|id| self.sessions.remove(&id));
        Ok(WireResponse {
            status: if removed.is_some() { 204 } else { 404 },
            body: Vec::new(),
        })
    }
    pub(super) fn rename_session(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let Some(session) = Self::session_of(request.path()) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        let Some(bytes) = request.body() else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        let Ok(title) = crate::wire::decode_rename(bytes) else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        if title.trim().is_empty()
            || title.chars().count() > 100
            || title.chars().any(char::is_control)
        {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        }
        let Some(entry) = self.sessions.get_mut(&session) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        entry.title = title.trim().to_owned();
        Ok(WireResponse {
            status: 204,
            body: Vec::new(),
        })
    }

    pub(super) fn inspect_instructions(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        match Self::session_of(request.path()) {
            Some(id) if self.sessions.contains_key(&id) => {
                Self::ok(serde_json::json!({"captured":false,"ambient":"","keys":[]}))
            }
            _ => Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            }),
        }
    }

    pub(super) fn reconcile_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        match Self::session_of(request.path()) {
            Some(id) if self.sessions.contains_key(&id) => Ok(WireResponse {
                status: 200,
                body: serde_json::json!({"data":{"sessionID":id.spelled(),"reconciled":0}})
                    .to_string()
                    .into_bytes(),
            }),
            _ => Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            }),
        }
    }

    pub(super) fn preset_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let session = Self::session_of(request.path()).and_then(|id| self.sessions.get_mut(&id));
        let Some(session) = session else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        if request.operation() == Operation::SessionPresetSelect {
            session.preset =
                crate::wire::decode_preset_selection(request.body().unwrap_or_default()).ok();
            if session.preset.is_none() {
                return Ok(WireResponse {
                    status: 400,
                    body: Vec::new(),
                });
            }
            return Ok(WireResponse {
                status: 204,
                body: Vec::new(),
            });
        }
        Self::ok(
            serde_json::json!({"data":{"selected":session.preset.map(crate::preset::name),"effective":crate::preset::name(session.preset.unwrap_or(crate::preset::Preset::Author))}}),
        )
    }

    pub(super) fn select_agent_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let Some(session) = Self::session_of(request.path()) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        let Some(bytes) = request.body() else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        let Ok(agent) = crate::wire::decode_agent_select(bytes) else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        // An agent outside the served roster is a 400 rather than a
        // silent accept. A double that accepted anything would let the
        // client ship a selection the product refuses.
        if !self.agents.iter().any(|row| row.id == agent) {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        }
        let Some(entry) = self.sessions.get_mut(&session) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        entry.agent = Some(agent);
        // 204, exactly as the frozen route declares. A 200 with a body
        // would be a shape the real product never produces.
        Ok(WireResponse {
            status: 204,
            body: Vec::new(),
        })
    }

    pub(super) fn select_model_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let Some(session) = Self::session_of(request.path()) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        let Some(bytes) = request.body() else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        let Ok((model, provider)) = crate::wire::decode_model_select(bytes) else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        // Matched on the PAIR. A model id alone is not unique across
        // providers, so accepting it alone here would make the double
        // agree with a client defect the product would not.
        let known = self
            .models
            .iter()
            .any(|row| row.id == model && row.provider_id == provider && row.enabled);
        if !known {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        }
        let Some(entry) = self.sessions.get_mut(&session) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        entry.variant =
            crate::wire::decode_model_variant(bytes).map_err(|_| TransportError::NotConnected)?;
        entry.model = Some((model, provider));
        Ok(WireResponse {
            status: 204,
            body: Vec::new(),
        })
    }

    pub(super) fn create_session_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        // The selection is READ from the request and recorded, so a
        // client that held a selection locally without sending it
        // creates a session this double reports as unselected. A double
        // that ignored the body would let that client pass the journey
        // witness while the real product defaulted the session.
        let Some(bytes) = request.body() else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        let Ok(selection) = crate::wire::decode_session_create(bytes) else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        let directory = selection.directory.unwrap_or_default();
        // The location must name a project this double serves. An
        // unknown directory is a 400: creating a session at a location
        // the catalog never offered is how a client ends up chatting
        // outside the project the screen names.
        if !self
            .projects
            .iter()
            .any(|project| project.worktree == directory)
        {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        }
        // The session-retention bound refuses VISIBLY, over the wire, as
        // a 503. A producer at its bound is declining work it is bounded
        // from doing — the same disposition the host's own admission
        // bound takes — and it is emphatically not a 500, which would
        // report a bound working correctly as a fault.
        let Some(id) = self.create_session("session") else {
            return Ok(WireResponse {
                status: 503,
                body: Vec::new(),
            });
        };
        let project = self
            .projects
            .iter()
            .find(|row| row.worktree == directory)
            .cloned();
        let (title, parent) = match self.sessions.get_mut(&id) {
            Some(entry) => {
                entry.project = project;
                entry.agent = selection.agent;
                entry.model = selection.model;
                entry.variant = selection.variant;
                (entry.title.clone(), entry.parent.clone())
            }
            None => (String::new(), None),
        };
        match crate::wire::session_info(&id, &title, &directory, parent.as_ref())
            .and_then(crate::wire::encode_session)
        {
            Ok(body) => Ok(WireResponse { status: 200, body }),
            Err(_) => Ok(WireResponse {
                status: 500,
                body: Vec::new(),
            }),
        }
    }

    pub(super) fn get_session_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let Some(session) = Self::session_of(request.path()) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        match self.session_snapshot(&session) {
            Some(Ok(body)) => Ok(WireResponse { status: 200, body }),
            Some(Err(_)) => Ok(WireResponse {
                status: 500,
                body: Vec::new(),
            }),
            None => Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            }),
        }
    }

    pub(super) fn subagent_model_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        if self.fault == Fault::SubagentModelUnavailable {
            return Ok(WireResponse {
                status: 503,
                body: Vec::new(),
            });
        }
        // NULL is a REAL value here: it means subagents inherit the
        // agent's model rather than "not answered". The double serves
        // whatever was set, defaulting to that inheritance.
        let selected = Self::session_of(request.path())
            .and_then(|session| self.subagent_models.get(&session).cloned())
            .flatten();
        match selected {
            Some(model) => Self::ok(serde_json::json!({
                "data": {"id": model.0, "providerID": model.1}
            })),
            None => Self::ok(serde_json::json!({"data": null})),
        }
    }
}
