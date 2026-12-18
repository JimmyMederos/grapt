use super::*;

fn previews(bytes: usize) -> Value {
    json!([
        {"relativePath": "a.rs", "diff": {"oldText": "x".repeat(bytes), "newText": "y".repeat(bytes)}},
        {"relativePath": "b.rs", "diff": {"oldText": "x".repeat(bytes), "newText": "y".repeat(bytes)}},
    ])
}

#[test]
fn a_receipt_without_oversized_files_keeps_every_field() {
    let metadata = json!({
        "durableCapture": "complete",
        "files": [{"relativePath": "a.rs", "patchOmitted": true}],
    });
    assert_eq!(bounded(metadata.clone()), metadata);
}

#[test]
fn oversized_files_are_replaced_and_marked_with_what_went() {
    let metadata = json!({"durableCapture": "complete", "files": previews(5_000)});
    assert!(
        !fits(&metadata),
        "the fixture must be over the reader's bound"
    );
    let bounded = bounded(metadata);
    assert!(fits(&bounded), "the bounded metadata must be readable");
    assert!(bounded.get("files").is_none());
    assert_eq!(bounded[DROPPED]["omitted"][0], "files");
    assert_eq!(bounded["durableCapture"], "complete");
}

#[test]
fn oversized_nested_calls_are_replaced_and_marked() {
    let calls: Vec<Value> = (0..40)
        .map(|index| json!({"name": "read", "detail": "d".repeat(300), "index": index}))
        .collect();
    let metadata = json!({"durableCapture": "complete", "toolCalls": calls});
    assert!(
        !fits(&metadata),
        "the fixture must be over the reader's bound"
    );
    let bounded = bounded(metadata);
    assert!(fits(&bounded), "the bounded metadata must be readable");
    assert!(bounded.get("toolCalls").is_none());
    assert_eq!(bounded[DROPPED]["omitted"][0], "toolCalls");
}

/// The fallback keeps both facts: the marker still names what was cut, even
/// when the remaining metadata alone is over the reader's bound, and it is
/// the one key left when nothing optional explains the size.
#[test]
fn the_marker_alone_still_names_what_was_cut() {
    let optional = json!({
        "durableCapture": "complete",
        "files": previews(5_000),
        "unexplained": "c".repeat(9_000),
    });
    let bare = json!({"durableCapture": "c".repeat(9_000)});
    for (metadata, cut) in [(optional, json!(["files"])), (bare, json!([]))] {
        assert!(
            !fits(&metadata),
            "the fixture must be over the reader's bound"
        );
        let bounded = bounded(metadata);
        assert!(fits(&bounded), "the marker alone must be readable");
        assert_eq!(bounded.as_object().map(|object| object.len()), Some(1));
        assert_eq!(bounded[DROPPED]["omitted"], cut);
    }
}
