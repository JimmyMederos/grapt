//! Imported fencing evidence cannot authorize a new append.

use grapt_store::{AggregateId, AppendInput};
use grapt_types::{EventFencing, EventId, EventVersion};
use serde_json::Value;

fn attempt(id: &EventId, aggregate: AggregateId, version: EventVersion, data: &Value) {
    let _ = AppendInput {
        id,
        writer: EventFencing::LegacyUnfenced,
        aggregate,
        kind_name: "session.input.admitted",
        version,
        created_ms: 0,
        data,
    };
}

fn main() {}
