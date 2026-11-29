//! Read-only project catalogs and workspace snapshots in the contract double.
//! All location resolution and producer state remain on ContractDouble.
use super::{ContractDouble, Fault};
use crate::{
    contract::Operation,
    transport::{TransportError, WireRequest, WireResponse},
    wire::Spelled,
};

impl ContractDouble {
    pub(super) fn catalog_route(
        &self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        match request.operation() {
            Operation::WorkspaceDiff => {
                let Some(project) = self.located(request) else {
                    return Ok(WireResponse {
                        status: 400,
                        body: Vec::new(),
                    });
                };
                let body = crate::wire::encode_workspace_diff(
                    project,
                    "UNSTAGED\ndiff --git a/fixture.txt b/fixture.txt\n-before\n+after\n",
                )
                .map_err(|error| TransportError::Io {
                    reason: error.to_string(),
                })?;
                Ok(WireResponse { status: 200, body })
            }
            Operation::ProjectList => match crate::wire::encode_projects(&self.projects) {
                Ok(body) => Ok(WireResponse { status: 200, body }),
                Err(_) => Ok(WireResponse {
                    status: 500,
                    body: Vec::new(),
                }),
            },
            Operation::ProjectCurrent => match self.located(request) {
                Some(project) => match crate::wire::encode_project_current(project) {
                    Ok(body) => Ok(WireResponse { status: 200, body }),
                    Err(_) => Ok(WireResponse {
                        status: 500,
                        body: Vec::new(),
                    }),
                },
                // A directory that resolves to no project is a 400 from the
                // frozen route, not an invented empty project.
                None => Ok(WireResponse {
                    status: 400,
                    body: Vec::new(),
                }),
            },
            Operation::AgentList => {
                let Some(project) = self.located(request) else {
                    return Ok(WireResponse {
                        status: 400,
                        body: Vec::new(),
                    });
                };
                match crate::wire::encode_agents(project, &self.agents) {
                    Ok(body) => Ok(WireResponse { status: 200, body }),
                    Err(_) => Ok(WireResponse {
                        status: 500,
                        body: Vec::new(),
                    }),
                }
            }
            Operation::ModelList => {
                let Some(project) = self.located(request) else {
                    return Ok(WireResponse {
                        status: 400,
                        body: Vec::new(),
                    });
                };
                match crate::wire::encode_models(project, &self.models) {
                    Ok(body) => Ok(WireResponse { status: 200, body }),
                    Err(error) => {
                        // The reason, not just the status: a 500 with no cause
                        // sent a witness looking in the wrong place.
                        eprintln!("double: model list encode refused: {error}");
                        Ok(WireResponse {
                            status: 500,
                            body: Vec::new(),
                        })
                    }
                }
            }
            Operation::ModelDefault => {
                let Some(project) = self.located(request) else {
                    return Ok(WireResponse {
                        status: 400,
                        body: Vec::new(),
                    });
                };
                // The default is the first ENABLED model, so the double never
                // hands back a default the picker itself would refuse.
                let default = self.models.iter().find(|model| model.enabled);
                match crate::wire::encode_model_default(project, default) {
                    Ok(body) => Ok(WireResponse { status: 200, body }),
                    Err(_) => Ok(WireResponse {
                        status: 500,
                        body: Vec::new(),
                    }),
                }
            }
            _ => Err(TransportError::NotConnected),
        }
    }

    pub(super) fn command_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let Some(project) = self.located(request) else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        Self::ok(
            serde_json::json!({"location": serde_json::json!({"directory":project.worktree,"project":{"id":project.id.spelled(),"directory":project.worktree}}), "data": []}),
        )
    }

    pub(super) fn provider_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let Some(project) = self.located(request) else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        Self::ok(
            serde_json::json!({"location": serde_json::json!({"directory":project.worktree,"project":{"id":project.id.spelled(),"directory":project.worktree}}), "data": [
                {"id":"double", "name":"Double", "package":"builtin:double", "settings":{"account":"account-primary"}},
                {"id":"other", "name":"Other", "package":"builtin:double", "settings":{"account":"account-secondary"}}
            ]}),
        )
    }

    pub(super) fn mcp_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        if self.fault == Fault::McpUnavailable {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        }
        // Every list request observed, the ones that fail location
        // resolution below included: the witness arms the bare 400
        // from the read past a count.
        self.mcp_list_reads += 1;
        let Some(project) = self.located(request) else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        // The unreadable config: the bare 400 with no body, named for
        // this project's worktree, or armed for the reads past a
        // count on any project.
        if self.mcp_unavailable.contains(&project.worktree)
            || (self.mcp_fail_after_reads > 0 && self.mcp_list_reads > self.mcp_fail_after_reads)
        {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        }
        // The refused-config shape: the 400 body is the frozen
        // InvalidRequestError, and its message — which the product
        // spells with the faulting file's name — is the whole
        // answer. A 500 here would mean this double could not spell
        // the one body it was asked for.
        if let Some(message) = &self.mcp_refusal {
            return match crate::wire::encode_invalid_request(message) {
                Ok(body) => Ok(WireResponse { status: 400, body }),
                Err(_) => Ok(WireResponse {
                    status: 500,
                    body: Vec::new(),
                }),
            };
        }
        let encoded = if request.operation() == Operation::McpInspect {
            let mut rows = self.mcp_servers.clone();
            for row in &mut rows {
                row.tools = Some(
                    if matches!(row.status, crate::wire::McpServerStatus::Connected) {
                        vec![
                            crate::wire::McpToolRow {
                                name: format!("{}_query", row.name),
                                omission: None,
                            },
                            crate::wire::McpToolRow {
                                name: format!("{}_withheld", row.name),
                                omission: Some("built-in name collision".to_owned()),
                            },
                        ]
                    } else {
                        Vec::new()
                    },
                );
            }
            crate::wire::encode_mcp_inspection(project, &rows)
        } else {
            crate::wire::encode_mcp_servers(project, &self.mcp_servers)
        };
        match encoded {
            Ok(body) => Ok(WireResponse { status: 200, body }),
            Err(_) => Ok(WireResponse {
                status: 500,
                body: Vec::new(),
            }),
        }
    }
}
