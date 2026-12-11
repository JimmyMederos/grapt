//! Read live execution state through its durable confirmation boundary.
use grapt_types::{ExecutionId, SessionId};
use serde_json::{Map, Value};

use super::LiveExecutor;
use crate::session_status;

impl LiveExecutor {
    pub(crate) fn session_state_fields(
        &self,
        connection: &rusqlite::Connection,
        session: &SessionId,
    ) -> Map<String, Value> {
        session_status::state_fields(&self.active, connection, session, None)
    }

    pub(crate) fn active_state_row(
        &self,
        connection: &rusqlite::Connection,
        session: &SessionId,
        execution: &ExecutionId,
    ) -> Value {
        let mut fields =
            session_status::state_fields(&self.active, connection, session, Some(execution));
        fields.insert("type".into(), serde_json::json!("running"));
        fields.insert("executionID".into(), serde_json::json!(execution.as_str()));
        Value::Object(fields)
    }
}
