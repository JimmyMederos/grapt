//! `_grapt/api`: a closed set of the product API's own operations, for an
//! attached Session, to a client that asked for them as it initialized.
//!
//! The client names an operation, never a path. What the service answers
//! comes back as it was, a refusal like a success, in as many lines as it
//! takes. A call goes out once: one whose answer was lost says its outcome is
//! unknown, and only the client may decide to ask again.

pub(super) mod answer;
mod held;

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use grapt_client::api::route;
use grapt_client::contract::{Method, Operation, SessionOperation};
use grapt_client::WireRequest;
use grapt_types::SessionId;
use serde_json::{json, Map, Value};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use super::wire::RpcFault;
use crate::ApiClientError;

/// What either side's capabilities call the door, and the method itself.
pub(super) const CAPABILITY: &str = "grapt/api";
pub(super) const METHOD: &str = "_grapt/api";

/// Calls one attached Session may have under way.
const MAX_SESSION_CALLS: usize = 8;
/// Requests to the door one connection may have under way.
pub(super) const MAX_CALLS: usize = 64;
const MAX_QUERY_VALUE_BYTES: usize = 4_096;

/// Every operation the door offers, in the order it advertises them.
const OFFERED: [SessionOperation; 9] = [
    SessionOperation::RewindPreview,
    SessionOperation::Rewind,
    SessionOperation::UndoPreview,
    SessionOperation::Undo,
    SessionOperation::RedoPreview,
    SessionOperation::Redo,
    SessionOperation::MessageList,
    SessionOperation::InstructionInspect,
    SessionOperation::Context,
];

/// What `initialize` says of the door.
pub(super) fn advertisement() -> Value {
    json!({
        "dto": grapt_api::wire::WIRE_DTO_VERSION,
        "operations": OFFERED.map(SessionOperation::operation_id),
    })
}

/// Whether a client's capabilities ask for the door: `true`, or an object of
/// its own preferences.
pub(super) fn asked_for(capabilities: &Value) -> bool {
    capabilities
        .get("_meta")
        .and_then(|meta| meta.get(CAPABILITY))
        .is_some_and(|asked| asked.is_object() || asked == &Value::Bool(true))
}

/// The door's own state on one connection.
#[derive(Debug, Default)]
pub(super) struct Door {
    /// The calls each Session has under way, kept by the calls themselves.
    calls: Mutex<BTreeMap<SessionId, Weak<Semaphore>>>,
    pub(super) held: Mutex<held::Held>,
}

impl Door {
    /// A place among `session`'s calls, or the fault that it has none left.
    pub(super) async fn enter(
        &self,
        session: &SessionId,
    ) -> Result<OwnedSemaphorePermit, RpcFault> {
        let mut calls = self.calls.lock().await;
        calls.retain(|_, slots| slots.strong_count() > 0);
        let slots = match calls.get(session).and_then(Weak::upgrade) {
            Some(slots) => slots,
            None => {
                let slots = Arc::new(Semaphore::new(MAX_SESSION_CALLS));
                calls.insert(session.clone(), Arc::downgrade(&slots));
                slots
            }
        };
        slots
            .try_acquire_owned()
            .map_err(|_| RpcFault::server_busy(MAX_SESSION_CALLS))
    }

    /// Drop what is still held for `session`, as it detaches.
    pub(super) async fn forget(&self, session: &SessionId) {
        self.held.lock().await.forget(session);
    }
}

/// One call, checked before anything is sent.
#[derive(Debug)]
pub(super) struct Call {
    pub(super) session: SessionId,
    pub(super) request: WireRequest,
}

/// The token a continuation names, which is all it may name.
pub(super) fn continuation<'a>(
    params: &Map<String, Value>,
    next: &'a Value,
) -> Result<&'a str, RpcFault> {
    if params.keys().any(|key| key != "next" && key != "_meta") {
        return Err(RpcFault::invalid_params(
            "`next` continues an answer on its own, with no other field",
        ));
    }
    next.as_str()
        .ok_or_else(|| RpcFault::invalid_params("`next` must be a string"))
}

pub(super) fn call(params: &Map<String, Value>) -> Result<Call, RpcFault> {
    const CALL_FIELDS: [&str; 6] = ["sessionId", "operation", "id", "query", "body", "_meta"];
    if let Some(key) = params
        .keys()
        .find(|key| !CALL_FIELDS.contains(&key.as_str()))
    {
        return Err(RpcFault::invalid_params_with_data(
            "unknown field",
            json!({ "field": key }),
        ));
    }
    let named = params
        .get("operation")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcFault::invalid_params("operation must be a string"))?;
    let operation = OFFERED
        .into_iter()
        .find(|offered| offered.operation_id() == named)
        .ok_or_else(|| {
            RpcFault::invalid_params_with_data(
                "operation is not offered",
                json!({ "operation": named }),
            )
        })?;
    let session = params
        .get("sessionId")
        .and_then(Value::as_str)
        .and_then(|session| session.parse().ok())
        .ok_or_else(|| RpcFault::invalid_params("sessionId is missing or malformed"))?;
    if params.get("id").is_some_and(|id| !id.is_null()) {
        return Err(RpcFault::invalid_params("operation takes no id"));
    }
    let request = with_query(addressed(operation, &session)?, operation, params)?;
    let body = params.get("body").filter(|body| !body.is_null());
    let request = match (operation.method(), body) {
        (Method::Get, None) => request,
        (Method::Get, Some(_)) => {
            return Err(RpcFault::invalid_params("operation takes no body"));
        }
        (_, body) => route::json(request, body.unwrap_or(&json!({}))).map_err(unaddressed)?,
    };
    Ok(Call { session, request })
}

fn addressed(operation: SessionOperation, session: &SessionId) -> Result<WireRequest, RpcFault> {
    match operation {
        SessionOperation::MessageList => route::history(session),
        operation => route::to(Operation::Session(operation), Some(session)),
    }
    .map_err(unaddressed)
}

fn unaddressed(_: ApiClientError) -> RpcFault {
    RpcFault::invalid_params("the operation could not be addressed; nothing was sent")
}

/// Add the query the client gave, of the parameters the operation has.
fn with_query(
    request: WireRequest,
    operation: SessionOperation,
    params: &Map<String, Value>,
) -> Result<WireRequest, RpcFault> {
    let known: &[&str] = match operation {
        SessionOperation::MessageList => &["limit", "order", "cursor"],
        _ => &[],
    };
    let query = match params.get("query") {
        None | Some(Value::Null) => return Ok(request),
        Some(Value::Object(query)) => query,
        Some(_) => return Err(RpcFault::invalid_params("query must be an object")),
    };
    query.iter().try_fold(request, |request, (key, value)| {
        if !known.contains(&key.as_str()) {
            return Err(RpcFault::invalid_params_with_data(
                "operation has no such query parameter",
                json!({ "parameter": key }),
            ));
        }
        let value = match value {
            Value::String(value) => value.clone(),
            Value::Number(value) if value.is_u64() => value.to_string(),
            _ => {
                return Err(RpcFault::invalid_params(
                    "a query parameter must be a string or a whole number",
                ));
            }
        };
        if value.len() > MAX_QUERY_VALUE_BYTES {
            return Err(RpcFault::invalid_params("a query parameter is too long"));
        }
        Ok(request.with_query(key, &value))
    })
}
