//! Signed parts are bounded by retained state, not by a signature-specific cap.
use super::{part, state, MAX_PART_BYTES};
use crate::{replay::ReplayBinding, AdapterState};
use serde_json::{json, Value};

fn signed(bytes: usize) -> Value {
    let empty = json!({"text":"","thought":true,"thoughtSignature":""})
        .to_string()
        .len();
    json!({"text":"","thought":true,"thoughtSignature":"S".repeat(bytes.saturating_sub(empty))})
}

#[test]
fn signed_part_fills_retained_state_and_one_byte_more_is_refused(
) -> Result<(), Box<dyn std::error::Error>> {
    let full = signed(MAX_PART_BYTES);
    assert_eq!(full.to_string().len(), MAX_PART_BYTES);
    let retained = state(&full, &ReplayBinding::fixture())?;
    assert!(retained.byte_len() <= AdapterState::MAX_BYTES);
    assert_eq!(
        part(&signed(MAX_PART_BYTES + 1)),
        Err("Gemini replay part exceeds its bound")
    );
    for bad in [
        json!({"thoughtSignature":""}),
        json!({"text":"x","thoughtSignature":7}),
    ] {
        assert_eq!(part(&bad), Err("Gemini thought signature is malformed"));
    }
    Ok(())
}

#[test]
fn only_parts_without_visible_text_or_a_call_are_reasoning(
) -> Result<(), Box<dyn std::error::Error>> {
    for (item, reasoning) in [
        (json!({"thoughtSignature":"sig"}), true),
        (json!({"text":"", "thoughtSignature":"sig"}), true),
        (json!({"text":"plan", "thought":true}), true),
        (json!({"text":"hi", "thoughtSignature":"sig"}), false),
        (
            json!({"functionCall":{"id":"c", "name":"read", "args":{}}}),
            false,
        ),
    ] {
        let replay = crate::ProviderReplay::restore(
            grapt_types::ProviderId::new("google").ok_or("provider")?,
            grapt_types::ModelId::new("gemini-3").ok_or("model")?,
            None,
            &json!({"kind":"gemini-part-v1", "binding":vec![0u8; 32], "item":item}).to_string(),
        )?;
        assert_eq!(replay.is_reasoning(), reasoning, "{item}");
    }
    Ok(())
}
