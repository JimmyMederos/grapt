//! Permission request and reply routes in the contract double.
use super::{ContractDouble, Fault};
use crate::transport::{TransportError, WireRequest, WireResponse};
use crate::wire::{SessionWireId, Spelled};

/// Permission-list call counter and delayed blocked-turn reveal state.
#[derive(Debug)]
pub(super) struct State {
    list_calls: usize,
    blocked_session: Option<SessionWireId>,
    reads_since_blocked: usize,
    reveal_after_reads: usize,
}

impl Default for State {
    fn default() -> Self {
        Self {
            list_calls: 0,
            blocked_session: None,
            reads_since_blocked: 0,
            reveal_after_reads: 2,
        }
    }
}

impl State {
    pub(super) fn block(&mut self, session: SessionWireId) {
        self.blocked_session = Some(session);
        self.reads_since_blocked = 0;
    }

    pub(super) fn calls(&self) -> usize {
        self.list_calls
    }

    fn take(&mut self) -> Option<SessionWireId> {
        self.list_calls += 1;
        let session = self.blocked_session.clone()?;
        self.reads_since_blocked += 1;
        if self.reads_since_blocked >= self.reveal_after_reads {
            self.blocked_session = None;
            Some(session)
        } else {
            None
        }
    }
}

impl ContractDouble {
    pub(super) fn permission_requests_route(&mut self) -> Result<WireResponse, TransportError> {
        if self.fault == Fault::PermissionListFailsAfterAnswer
            && self
                .permissions
                .values()
                .flatten()
                .any(|ask| ask.settled.is_some())
        {
            return Ok(WireResponse {
                status: 503,
                body: Vec::new(),
            });
        }
        if let Some(session) = self.permission_polls.take() {
            let _ = self.ask_permission(&session, "shell: write j03.txt");
        }
        let rows: Vec<serde_json::Value> = self
            .permissions
            .iter()
            .flat_map(|(session, asks)| {
                asks.iter()
                    .filter(|ask| ask.settled.is_none())
                    .map(move |ask| ask.row(session))
            })
            .collect();
        Self::ok(serde_json::json!({
            "location": {
                "directory": "/work",
                "project": {"id": "prj_double", "directory": "/work"}
            },
            "data": rows,
            "hasMore": false
        }))
    }

    pub(super) fn session_permissions_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let Some(session) = Self::session_of(request.path()) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        let rows: Vec<serde_json::Value> = self
            .permissions(&session)
            .iter()
            .filter(|ask| ask.settled.is_none())
            .map(|ask| ask.row(&session))
            .collect();
        Self::ok(serde_json::json!({"data": rows, "hasMore": false}))
    }

    pub(super) fn create_permission_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let Some(session) = Self::session_of(request.path()) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        let Some(body) = request.body() else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        let action = match crate::wire::decode_permission_create(body) {
            Ok(action) => action,
            Err(_) => {
                return Ok(WireResponse {
                    status: 400,
                    body: Vec::new(),
                })
            }
        };
        match self.ask_permission(&session, &action) {
            Some(id) => Self::ok(serde_json::json!({"data": {"id": id, "effect": "ask"}})),
            None => Ok(WireResponse {
                status: 503,
                body: Vec::new(),
            }),
        }
    }

    pub(super) fn get_permission_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let (Some(session), Some(request_id)) = (
            Self::session_of(request.path()),
            Self::request_of(request.path()),
        ) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        match self
            .permissions(&session)
            .iter()
            .find(|ask| ask.request_id == request_id)
        {
            Some(ask) if ask.settled.is_none() => Self::ok(serde_json::json!({"data": {
                "id": ask.request_id,
                "sessionID": session.spelled(),
                "action": ask.title,
                "resources": [],
                "status": "pending"
            }})),
            Some(_) | None => Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            }),
        }
    }

    pub(super) fn reply_permission_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        if self.fault == Fault::PermissionReplyConflict {
            return Ok(WireResponse {
                status: 409,
                body: Vec::new(),
            });
        }
        let (Some(session), Some(request_id)) = (
            Self::session_of(request.path()),
            Self::request_of(request.path()).map(str::to_owned),
        ) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        let Some(body) = request.body() else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        let choice = match crate::wire::decode_permission_reply(body) {
            Ok(choice) => choice,
            Err(_) => {
                return Ok(WireResponse {
                    status: 400,
                    body: Vec::new(),
                })
            }
        };
        let Some(asks) = self.permissions.get_mut(&session) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        let Some(ask) = asks.iter_mut().find(|ask| ask.request_id == request_id) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        if ask.settled.is_some() {
            // The open-request surface no longer exposes terminal
            // rows. A conflicting second answer therefore has the
            // same permission-not-found shape as the real product.
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        }
        ask.settled = Some(choice);
        Ok(WireResponse {
            status: 204,
            body: Vec::new(),
        })
    }
}
