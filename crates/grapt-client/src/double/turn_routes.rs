//! Input admission and execution routes in the contract double.
use super::{ContractDouble, DoubleMessage, Fault};
use crate::contract::EventMember;
use crate::transport::{TransportError, WireRequest, WireResponse};
use crate::wire::Spelled;

impl ContractDouble {
    pub(super) fn pending_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        if Self::session_of(request.path()).is_some_and(|id| self.sessions.contains_key(&id)) {
            Self::ok(serde_json::json!({"data": []}))
        } else {
            Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            })
        }
    }

    pub(super) fn prompt_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let Some(session) = Self::session_of(request.path()) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        // Decoded through the REAL request DTO. A body the contract
        // refuses is a 400 here, not a silently defaulted empty string.
        let Some(bytes) = request.body() else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        let Ok(text) = crate::wire::decode_prompt(bytes) else {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        };
        // The double's scripted vocabulary. A prompt beginning `ask:`
        // raises a permission and one beginning `form:` raises a form,
        // instead of running a turn.
        //
        // This exists so the SHIPPED BINARY can reach the two states a
        // run waits in. Every in-crate witness raises them directly
        // through `ask_permission` and `raise_form`, which a separate
        // process cannot call — so without a prompt that means "wait
        // for me", the permission and form panes would be provable only
        // in memory and never capturable from the real client under a
        // real terminal. That is exactly the gap the PTY harness exists
        // to close, and it is where three shipped defects were already
        // found.
        //
        // It is a property of the DOUBLE and never of the product: the
        // real product raises these when its own work needs an answer.
        if let Some(title) = text.strip_prefix("ask:") {
            let _ = self.ask_permission(&session, title.trim());
            return Self::ok(serde_json::json!({"accepted": true}));
        }
        if let Some(title) = text.strip_prefix("form:") {
            let _ = self.raise_form(&session, title.trim());
            return Self::ok(serde_json::json!({"accepted": true}));
        }
        // An input id already admitted, as the product's inbox reads
        // it: an exact retry in the same session is answered, not run
        // again; the same id with another session or text is a 409.
        let input = crate::wire::decode_prompt_id(bytes).ok().flatten();
        if let Some(held) = input.as_deref().and_then(|id| self.admitted_input(id)) {
            if held == (&session, text.as_str()) {
                return Self::ok(serde_json::json!({"accepted": true}));
            }
            return Ok(WireResponse {
                status: 409,
                body: Vec::new(),
            });
        }
        let lost = || TransportError::AfterSend {
            reason: "the double lost the reply".to_owned(),
        };
        if self.fault == Fault::PromptLostBeforeAdmission {
            self.fault = Fault::None;
            return Err(lost());
        }
        self.run_turn_as(&session, &text, &format!("echo {text}"), input);
        match self.fault {
            Fault::PromptReplyLost => {
                self.fault = Fault::None;
                Err(lost())
            }
            Fault::PromptReplyLostUnconfirmed => {
                self.fault = Fault::MessageListUnavailable;
                Err(lost())
            }
            _ => Self::ok(serde_json::json!({"accepted": true})),
        }
    }

    pub(super) fn interrupt_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        let Some(session) = Self::session_of(request.path()) else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        let execution = self.mint("exe");
        let data = serde_json::json!({
            "sessionID": session.spelled(),
            "executionID": execution
        });
        // The real terminal is committed before publication. Hydration
        // must see the interruption, not an older successful message.
        self.record(&session, DoubleMessage::Interrupted);
        self.append(&session, EventMember::ExecutionStarted, data.clone());
        self.append(&session, EventMember::ExecutionInterrupted, data);
        self.observe_state(&session, "interrupted", Some(execution));
        // As the product does: interrupting cancels the tool that was
        // asking, so its ask leaves the open-request list.
        self.withdraw_permissions(&session);
        Self::ok(serde_json::json!({"interrupted": true}))
    }

    pub(super) fn compact_route(
        &mut self,
        request: &WireRequest,
    ) -> Result<WireResponse, TransportError> {
        // As the product: only a known session is admitted.
        let Some(session) =
            Self::session_of(request.path()).filter(|session| self.sessions.contains_key(session))
        else {
            return Ok(WireResponse {
                status: 404,
                body: Vec::new(),
            });
        };
        if crate::wire::decode_compact(request.body().unwrap_or_default()).is_err() {
            return Ok(WireResponse {
                status: 400,
                body: Vec::new(),
            });
        }
        if self.compactions.len() >= self.bounds.max_retained_log_entries {
            return Ok(WireResponse {
                status: 409,
                body: Vec::new(),
            });
        }
        // Admission only, as the product: the compaction runs in the
        // session's next input, so nothing is appended to the feed.
        let input = self.mint("msg_");
        self.compactions.push(session.clone());
        Self::ok(serde_json::json!({"data": {
            "admittedSeq": self.compactions.len(),
            "id": input,
            "sessionID": session.spelled(),
            "timeCreated": 0,
            "type": "compaction",
        }}))
    }
}
