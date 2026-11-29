//! History observed for one ACP prompt.
use serde_json::Value;

/// This prompt's history rows, or its not-run-yet notice when it is queued.
pub(super) enum PromptRows {
    Rows(Vec<Value>),
    Queued(String, String),
}
