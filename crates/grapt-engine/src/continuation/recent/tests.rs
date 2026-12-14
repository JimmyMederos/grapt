use super::{select_recent, ConversationEntry, SelectedRecent};

/// One corpus recent value as UTF-16 units: the plain string form, or the
/// internal "secode.unit16" object form carrying big-endian units in
/// canonical base64.
fn recent_text(value: &serde_json::Value) -> Result<Vec<u16>, String> {
    use base64::Engine as _;
    if let Some(text) = value.as_str() {
        return Ok(text.encode_utf16().collect());
    }
    let encoded = value
        .get("secode.unit16")
        .and_then(serde_json::Value::as_str)
        .ok_or("a recent value is neither a string nor a unit object")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| error.to_string())?;
    Ok(bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect())
}

#[test]
fn corpus_pins_the_oracle_selection() -> Result<(), String> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/session-recent-parity/cases.json"
    );
    let raw = std::fs::read_to_string(path).map_err(|error| {
        format!("the session-recent-parity corpus is absent or unreadable: {error}")
    })?;
    let doc: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|error| format!("the session-recent-parity corpus is malformed: {error}"))?;
    if doc.get("schema").and_then(serde_json::Value::as_str)
        != Some("session-recent-parity-corpus/v1")
    {
        return Err("the session-recent-parity corpus has an unexpected schema".to_owned());
    }
    let cases = doc
        .get("cases")
        .and_then(serde_json::Value::as_array)
        .ok_or("the session-recent-parity corpus has no cases")?;
    let mut empty_public = false;
    let mut nonempty_public = false;
    for case in cases {
        let id = case
            .get("id")
            .and_then(serde_json::Value::as_str)
            .ok_or("a corpus case has no id")?
            .to_owned();
        let keep_tokens = case
            .get("keep_tokens")
            .and_then(serde_json::Value::as_u64)
            .ok_or("a corpus case has no keep_tokens")?;
        let previous_recent = recent_text(
            case.get("previous_recent")
                .ok_or("a corpus case has no previous_recent")?,
        )
        .map_err(|error| format!("case {id} previous_recent is not a recent value: {error}"))?;
        let rows = case
            .get("entries")
            .and_then(serde_json::Value::as_array)
            .ok_or("a corpus case has no entries")?;
        let entries: Vec<ConversationEntry> = rows
            .iter()
            .map(|row| {
                let text = recent_text(row.get("text").ok_or("corpus entry has no text")?)
                    .map_err(|error| format!("corpus entry text is not a recent value: {error}"))?;
                Ok(ConversationEntry {
                    seq: row
                        .get("seq")
                        .and_then(serde_json::Value::as_u64)
                        .ok_or("corpus entry has no seq")?,
                    user: row
                        .get("user")
                        .and_then(serde_json::Value::as_bool)
                        .ok_or("corpus entry has no user")?,
                    text,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let SelectedRecent {
            head,
            recent,
            public,
        } = select_recent(&entries, keep_tokens, &previous_recent)
            .map_err(|error| format!("case {id} refused: {error}"))?;
        let expected = |key: &str| -> Result<Vec<u16>, String> {
            recent_text(
                case.get(key)
                    .ok_or_else(|| format!("case {id} has no {key}"))?,
            )
            .map_err(|error| format!("case {id} {key} is not a recent value: {error}"))
        };
        assert_eq!(
            head,
            expected("expected_head")?,
            "case {id}: head diverges from the frozen oracle"
        );
        assert_eq!(
            recent,
            expected("expected_recent")?,
            "case {id}: recent diverges from the frozen oracle"
        );
        assert_eq!(
            public,
            expected("expected_public")?,
            "case {id}: public diverges from the frozen oracle"
        );
        if public.is_empty() {
            empty_public = true;
        } else {
            nonempty_public = true;
        }
    }
    if !empty_public {
        return Err("the corpus lost its legitimately empty publication".to_owned());
    }
    if !nonempty_public {
        return Err("the corpus lost its non-empty publication".to_owned());
    }
    Ok(())
}
