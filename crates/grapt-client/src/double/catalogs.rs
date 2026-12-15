//! Read-only project catalogs and workspace snapshots in the contract double.
use super::{ContractDouble, Fault};
use crate::{
    contract::Operation,
    transport::{TransportError, WireRequest, WireResponse},
    wire::Spelled,
    CatalogOperation, McpOperation,
};
use std::collections::BTreeSet;

/// Project, agent, model and MCP catalog state served by the contract double.
#[derive(Debug)]
pub(super) struct State {
    projects: Vec<crate::wire::ProjectRow>,
    agents: Vec<crate::wire::AgentRow>,
    models: Vec<crate::wire::ModelRow>,
    mcp_servers: Vec<crate::wire::McpServerRow>,
    mcp_refusal: Option<String>,
    mcp_unavailable: BTreeSet<String>,
    mcp_fail_after_reads: usize,
    mcp_list_reads: usize,
}

impl State {
    pub(super) fn new(
        projects: Vec<crate::wire::ProjectRow>,
        agents: Vec<crate::wire::AgentRow>,
        models: Vec<crate::wire::ModelRow>,
        mcp_servers: Vec<crate::wire::McpServerRow>,
    ) -> Self {
        Self {
            projects,
            agents,
            models,
            mcp_servers,
            mcp_refusal: None,
            mcp_unavailable: BTreeSet::new(),
            mcp_fail_after_reads: 0,
            mcp_list_reads: 0,
        }
    }

    pub(super) fn project(&self, directory: Option<&str>) -> Option<&crate::wire::ProjectRow> {
        match directory {
            Some(directory) => self.project_by_worktree(directory),
            None => self.projects.first(),
        }
    }

    pub(super) fn project_by_worktree(&self, directory: &str) -> Option<&crate::wire::ProjectRow> {
        self.projects
            .iter()
            .find(|project| project.worktree == directory)
    }

    pub(super) fn offers_agent(&self, agent: &crate::wire::AgentWireId) -> bool {
        self.agents.iter().any(|row| &row.id == agent)
    }

    pub(super) fn offers_model(
        &self,
        model: &crate::wire::ModelWireId,
        provider: &crate::wire::ProviderWireId,
    ) -> bool {
        self.models
            .iter()
            .any(|row| &row.id == model && &row.provider_id == provider && row.enabled)
    }

    pub(super) fn models(&self) -> &[crate::wire::ModelRow] {
        &self.models
    }

    pub(super) fn push(&mut self, row: crate::wire::ModelRow) {
        self.models.push(row);
    }

    #[cfg(test)]
    pub(super) fn refuse_mcp_list(&mut self, message: impl Into<String>) {
        self.mcp_refusal = Some(message.into());
        self.mcp_servers.clear();
    }

    #[cfg(test)]
    pub(super) fn mark_mcp_unavailable(&mut self, worktree: impl Into<String>) {
        self.mcp_unavailable.insert(worktree.into());
    }

    #[cfg(test)]
    pub(super) fn fail_mcp_after_reads(&mut self, n: usize) {
        self.mcp_fail_after_reads = n;
    }

    fn default_model(&self) -> Option<&crate::wire::ModelRow> {
        self.models.iter().find(|model| model.enabled)
    }

    fn record(&mut self) {
        self.mcp_list_reads += 1;
    }

    fn unavailable(&self, worktree: &str) -> bool {
        self.mcp_unavailable.contains(worktree)
            || (self.mcp_fail_after_reads > 0 && self.mcp_list_reads > self.mcp_fail_after_reads)
    }

    fn mcp_refusal(&self) -> Option<&str> {
        self.mcp_refusal.as_deref()
    }

    fn mcp_servers(&self, inspect: bool) -> Vec<crate::wire::McpServerRow> {
        let mut rows = self.mcp_servers.clone();
        if inspect {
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
        }
        rows
    }
}

impl ContractDouble {
    pub(super) fn catalog_route(
        &self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        match request.operation() {
            Operation::Catalog(CatalogOperation::WorkspaceDiff) => {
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
            Operation::Catalog(CatalogOperation::ProjectList) => {
                match crate::wire::encode_projects(&self.catalogs.projects) {
                    Ok(body) => Ok(WireResponse { status: 200, body }),
                    Err(_) => Ok(WireResponse {
                        status: 500,
                        body: Vec::new(),
                    }),
                }
            }
            Operation::Catalog(CatalogOperation::ProjectCurrent) => match self.located(request) {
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
            Operation::Catalog(CatalogOperation::AgentList) => {
                let Some(project) = self.located(request) else {
                    return Ok(WireResponse {
                        status: 400,
                        body: Vec::new(),
                    });
                };
                match crate::wire::encode_agents(project, &self.catalogs.agents) {
                    Ok(body) => Ok(WireResponse { status: 200, body }),
                    Err(_) => Ok(WireResponse {
                        status: 500,
                        body: Vec::new(),
                    }),
                }
            }
            Operation::Catalog(CatalogOperation::ModelList) => {
                let Some(project) = self.located(request) else {
                    return Ok(WireResponse {
                        status: 400,
                        body: Vec::new(),
                    });
                };
                match crate::wire::encode_models(project, &self.catalogs.models) {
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
            Operation::Catalog(CatalogOperation::ModelDefault) => {
                let Some(project) = self.located(request) else {
                    return Ok(WireResponse {
                        status: 400,
                        body: Vec::new(),
                    });
                };
                // The default is the first ENABLED model, so the double never
                // hands back a default the picker itself would refuse.
                let default = self.catalogs.default_model();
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
        self.catalogs.record();
        let Some(project) = self.located(request) else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        // The unreadable config: the bare 400 with no body, named for
        // this project's worktree, or armed for the reads past a
        // count on any project.
        if self.catalogs.unavailable(&project.worktree) {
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
        if let Some(message) = self.catalogs.mcp_refusal() {
            return match crate::wire::encode_invalid_request(message) {
                Ok(body) => Ok(WireResponse { status: 400, body }),
                Err(_) => Ok(WireResponse {
                    status: 500,
                    body: Vec::new(),
                }),
            };
        }
        let inspect = request.operation() == Operation::Mcp(McpOperation::Inspect);
        let rows = self.catalogs.mcp_servers(inspect);
        let encoded = if inspect {
            crate::wire::encode_mcp_inspection(project, &rows)
        } else {
            crate::wire::encode_mcp_servers(project, &rows)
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
