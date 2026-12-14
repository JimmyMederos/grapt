//! MCP progress and catalog hints reach the real hub in their wire shapes.
use super::*;
use grapt_types::{MessageId, SessionId, ToolCallId};
use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn delivered(
    feed: &grapt_api::wire::DogfoodEventSubscription,
) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    feed.cancel();
    let mut values = Vec::new();
    for _ in 0..64 {
        let Some(frame) = feed.next_frame()? else {
            break;
        };
        let text = std::str::from_utf8(&frame)?;
        if let Some(data) = text.lines().find_map(|line| line.strip_prefix("data:")) {
            values.push(serde_json::from_str(data.trim())?);
        }
    }
    Ok(values)
}

#[test]
fn progress_and_catalog_hints_reach_the_hub_in_their_wire_shapes() -> TestResult {
    let hub = crate::application::event_hub()?;
    let feed = hub.subscribe_host()?;
    let events = HubEvents::location(Arc::clone(&hub));
    let session: SessionId = "ses_progress".parse()?;
    let message: MessageId = "msg_progress".parse()?;
    let call = ToolCallId::new("call_parent").ok_or("call identity")?;
    let source = ToolCallId::new("call_source").ok_or("source identity")?;
    for (event, text, status) in [
        ("evt_progress_running", "42%", ProgressStatus::Running),
        ("evt_progress_completed", "", ProgressStatus::Completed),
    ] {
        events.tool_progress(ToolProgress {
            event: &event.parse()?,
            created_ms: 7,
            session: &session,
            message: &message,
            call: &call,
            source_call: &source,
            tool: "fixture_echo",
            text,
            status,
        });
    }
    for (event, resource) in [("evt_catalog", false), ("evt_resource", true)] {
        events.catalog_changed(CatalogChange {
            event: event.parse()?,
            created_ms: 8,
            scope: "ab".repeat(32),
            resource,
        });
    }
    let values = delivered(&feed)?;
    let mut progress = Vec::new();
    for value in values
        .iter()
        .filter(|value| value["type"] == "session.tool.progress")
    {
        let data: ToolProgressData = serde_json::from_value(value["data"].clone())?;
        assert_eq!(data.session(), &session);
        assert_eq!(data.message(), &message);
        assert_eq!(data.call(), &call);
        assert_eq!(data.source_call(), Some(&source));
        for entry in data.metadata().calls() {
            assert_eq!(entry.tool(), "fixture_echo");
            progress.push((entry.message().map(str::to_owned), entry.status()));
        }
    }
    assert_eq!(
        progress,
        [
            (Some("42%".to_owned()), ToolProgressStatus::Running),
            (Some(String::new()), ToolProgressStatus::Completed),
        ]
    );
    let hints: Vec<_> = values
        .iter()
        .filter(|value| {
            value["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("mcp."))
        })
        .map(|value| (value["type"].clone(), value["data"]["scope"].clone()))
        .collect();
    assert_eq!(
        hints,
        [
            (
                Value::from("mcp.catalog.changed"),
                Value::from("ab".repeat(32))
            ),
            (
                Value::from("mcp.resource.changed"),
                Value::from("ab".repeat(32))
            ),
        ]
    );
    Ok(())
}
