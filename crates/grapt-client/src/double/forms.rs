//! Form discovery and settlement routes in the contract double.
use super::{ContractDouble, Fault};
use crate::contract::{FormOperation, Operation};
use crate::transport::{TransportError, WireRequest, WireResponse};
use crate::wire::{SessionWireId, Spelled};

/// Scheduled delayed form-reveal state held by the contract double.
#[derive(Debug, Default)]
pub(super) struct State {
    scheduled: Option<(SessionWireId, String, usize)>,
    list_reads: usize,
}

impl State {
    /// Advance scheduled form reveals on a session form-list read.
    fn take(&mut self) -> Option<(SessionWireId, String)> {
        let (session, title, after) = self.scheduled.clone()?;
        self.list_reads += 1;
        if self.list_reads >= after {
            self.scheduled = None;
            Some((session, title))
        } else {
            None
        }
    }
}

impl ContractDouble {
    pub(super) fn form_requests_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let Some(project) = self.located(request) else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        // Only OPEN forms are on the outstanding surface. Suspended
        // counts as open: a shutdown does not answer a question, and a
        // client that stopped listing it would lose the only route back
        // to a form the product still expects an answer for.
        let rows: Vec<crate::wire::FormRow> = self
            .forms
            .iter()
            .filter(|form| form.state.is_open())
            .map(|form| form.row.clone())
            .collect();
        match crate::wire::encode_form_requests(project, &rows) {
            Ok(body) => Ok(WireResponse { status: 200, body }),
            Err(_) => Ok(WireResponse {
                status: 500,
                body: Vec::new(),
            }),
        }
    }

    pub(super) fn session_forms_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        if self.fault == Fault::FormsUnavailable {
            return Ok(WireResponse {
                status: 503,
                body: Vec::new(),
            });
        }
        // A QUESTION THAT ARRIVES WHILE THE CLIENT IS LOOKING. Like the
        // permission reveal above, the producer raises it after a
        // declared number of reads rather than before the first one —
        // so a form scheduled this way can be seen ONLY by a client
        // that reads the list again on its own. A form raised up front
        // is delivered by the read every client makes at startup, and a
        // witness built on one proves nothing about polling.
        if let Some((session, title)) = self.form_polls.take() {
            let _ = self.raise_form(&session, &title);
        }
        let Some(session) = Self::session_of(request.path()) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        if !self.sessions.contains_key(&session) {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        }
        // Scoped by the session in the PATH, so a client that read the
        // per-session route and rendered every form on the floor would
        // fail here rather than showing one session's questions under
        // another session's transcript.
        let rows: Vec<crate::wire::FormRow> = self
            .forms
            .iter()
            .filter(|form| form.row.owner.session() == Some(&session) && form.state.is_open())
            .map(|form| form.row.clone())
            .collect();
        match crate::wire::encode_session_forms(&rows) {
            Ok(body) => Ok(WireResponse { status: 200, body }),
            Err(_) => Ok(WireResponse {
                status: 500,
                body: Vec::new(),
            }),
        }
    }

    pub(super) fn get_form_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let (Some(session), Some(form_id)) = (
            Self::session_of(request.path()),
            Self::form_of(request.path()).map(str::to_owned),
        ) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        let Some(form) = self.forms.iter().find(|form| {
            form.row.id.spelled() == form_id && form.row.owner.session() == Some(&session)
        }) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        // A settled form is still READABLE by its own identity. Only
        // the outstanding LIST drops it: "no longer outstanding" and
        // "no longer exists" are different answers, and a client that
        // could not tell them apart could not report an answered form
        // as answered.
        let encoded = if request.operation() == Operation::Form(FormOperation::SessionGet) {
            crate::wire::encode_form(&form.row)
        } else {
            crate::wire::encode_form_state(&form.state)
        };
        match encoded {
            Ok(body) => Ok(WireResponse { status: 200, body }),
            Err(_) => Ok(WireResponse {
                status: 500,
                body: Vec::new(),
            }),
        }
    }

    pub(super) fn settle_form_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let cancelling = request.operation() == Operation::Form(FormOperation::SessionCancel);
        let (Some(session), Some(form_id)) = (
            Self::session_of(request.path()),
            Self::form_of(request.path()).map(str::to_owned),
        ) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        // The answer is decoded BEFORE the form is looked up, so an
        // unparseable body is 400 whatever the form's state is. A
        // decode after the settled check would report `409` for a
        // request the server could never have applied.
        let answer = if cancelling {
            None
        } else {
            let Some(body) = request.body() else {
                return Ok(WireResponse {
                    status: 400,
                    body: Vec::new(),
                });
            };
            match crate::wire::decode_form_reply(body) {
                Ok(answer) => Some(answer),
                Err(_) => {
                    return Ok(WireResponse {
                        status: 400,
                        body: Vec::new(),
                    })
                }
            }
        };
        let Some(form) = self.forms.iter_mut().find(|form| {
            form.row.id.spelled() == form_id && form.row.owner.session() == Some(&session)
        }) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        if !form.state.is_open() {
            // 409, NOT the permission surface's 404. The frozen record
            // gives forms their own `FormAlreadySettledError`, and the
            // difference is the whole anti-resurrection property: "you
            // are too late" is a different fact from "there is no such
            // form", and a client told the wrong one would re-ask.
            return Ok(WireResponse {
                status: 409,
                body: Vec::new(),
            });
        }
        // A SUSPENDED form settles here exactly as a pending one does.
        // That is the point: suspension is nonterminal, so a later
        // answer is truthful, and it settles the FORM without
        // resurrecting the waiter that was lost with the process.
        form.state = match answer {
            Some(answer) => crate::wire::FormState::Answered(answer),
            None => crate::wire::FormState::Cancelled,
        };
        Ok(WireResponse {
            status: 204,
            body: Vec::new(),
        })
    }
}
