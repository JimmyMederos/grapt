//! A bounded hash-only snapshot of one staged request. Usage stays in its own facts.
use grapt_types::request_cache::{
    ContextCompilerMode, PrefixBoundaryReason, RequestCacheFingerprint, RequestComponents,
    RequestHash, MAX_PREFIX_ITEMS,
};
use grapt_types::{PhysicalAttemptId, StepNumber};
use serde_json::{json, Map, Value};

#[derive(Debug, thiserror::Error)]
pub enum RequestCacheDecodeError {
    #[error("invalid request hash")]
    InvalidHash,
    #[error("invalid request cache fact")]
    InvalidFact,
    #[error("invalid request cache attempt")]
    InvalidAttempt,
    #[error("invalid request cache Step")]
    InvalidStep,
    #[error("missing request fingerprint")]
    MissingFingerprint,
    #[error("invalid request fingerprint")]
    InvalidFingerprint,
    #[error("missing request hash")]
    MissingHash,
    #[error("invalid request input count")]
    InvalidInputCount,
    #[error("request prefix bound")]
    PrefixBound,
    #[error("request prefix count mismatch")]
    PrefixCountMismatch,
    #[error("unsupported request cache version")]
    UnsupportedVersion,
    #[error("invalid request cache boundary reason")]
    InvalidBoundaryReason,
    #[error("invalid request cache wire bytes")]
    InvalidWireBytes,
    #[error("invalid request cache stable prefix bytes")]
    InvalidStablePrefixBytes,
    #[error("invalid request cache compiler mode")]
    InvalidCompilerMode,
}

impl From<RequestCacheDecodeError> for String {
    fn from(error: RequestCacheDecodeError) -> Self {
        error.to_string()
    }
}

pub const KIND: &str = "session.request.cache";
pub const MAX_RECORD_BYTES: usize = 36 * 1024;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestCacheFact {
    pub attempt: PhysicalAttemptId,
    pub step: StepNumber,
    pub fingerprint: Option<RequestCacheFingerprint>,
}

/// Backward-compatible v2 request cache fact carrying closed-enum boundary
/// attribution and byte counts only — never prompts, paths, text, or errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestCacheFactV2 {
    pub fact: RequestCacheFact,
    pub boundary_reason: Option<PrefixBoundaryReason>,
    pub wire_bytes: Option<u64>,
    pub stable_prefix_bytes: Option<u64>,
    pub compiler_mode: Option<ContextCompilerMode>,
}

impl RequestCacheFactV2 {
    pub fn from_v1(fact: RequestCacheFact) -> Self {
        Self {
            fact,
            boundary_reason: None,
            wire_bytes: None,
            stable_prefix_bytes: None,
            compiler_mode: None,
        }
    }
}

pub fn hash_hex(hash: &RequestHash) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(64);
    for byte in hash {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    text
}
fn parse_hash(value: &Value) -> Result<RequestHash, RequestCacheDecodeError> {
    let text = value
        .as_str()
        .filter(|text| text.len() == 64)
        .ok_or(RequestCacheDecodeError::InvalidHash)?;
    let mut hash = [0; 32];
    let nibble = |byte| match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(RequestCacheDecodeError::InvalidHash),
    };
    for (out, pair) in hash.iter_mut().zip(text.as_bytes().chunks_exact(2)) {
        *out = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Ok(hash)
}
pub fn encode(fact: &RequestCacheFact) -> Value {
    let fingerprint = fact.fingerprint.as_ref().map(|fp| {
        let c = fp.components();
        let mut value = json!({"target":hash_hex(&c.target),"cacheKey":hash_hex(&c.cache_key),
            "routing":hash_hex(&c.routing),"tools":hash_hex(&c.tools),
            "instructions":hash_hex(&c.instructions),"options":hash_hex(&c.options),
            "input":hash_hex(&c.input),"inputItems":fp.input_items(),
            "prefixes":fp.prefixes().iter().map(hash_hex).collect::<Vec<_>>()});
        if let Some((count, hash)) = fp.boundary() {
            value["boundary"] = json!([count, hash_hex(&hash)]);
        }
        if let Some(hash) = fp.marker_ttls() {
            value["markerTtls"] = json!(hash_hex(&hash));
        }
        if let Some(hash) = fp.markers() {
            value["markers"] = json!(hash_hex(&hash));
        }
        value
    });
    json!({"attempt":fact.attempt.as_str(),"step":fact.step.value(),"fingerprint":fingerprint})
}

pub fn encode_v2(fact: &RequestCacheFactV2) -> Value {
    let mut base = encode(&fact.fact);
    if let Some(object) = base.as_object_mut() {
        if let Some(reason) = fact.boundary_reason {
            object.insert(
                "boundaryReason".to_owned(),
                Value::String(reason.as_str().to_owned()),
            );
        }
        if let Some(wire_bytes) = fact.wire_bytes {
            object.insert("wireBytes".to_owned(), json!(wire_bytes));
        }
        if let Some(stable_prefix_bytes) = fact.stable_prefix_bytes {
            object.insert("stablePrefixBytes".to_owned(), json!(stable_prefix_bytes));
        }
        if let Some(mode) = fact.compiler_mode {
            object.insert(
                "compilerMode".to_owned(),
                Value::String(mode.as_str().to_owned()),
            );
        }
    }
    base
}

fn decode_core(object: &Map<String, Value>) -> Result<RequestCacheFact, RequestCacheDecodeError> {
    let attempt = object
        .get("attempt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .and_then(PhysicalAttemptId::new)
        .ok_or(RequestCacheDecodeError::InvalidAttempt)?;
    let step = object
        .get("step")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .and_then(StepNumber::new)
        .ok_or(RequestCacheDecodeError::InvalidStep)?;
    let raw = object
        .get("fingerprint")
        .ok_or(RequestCacheDecodeError::MissingFingerprint)?;
    let fingerprint = if raw.is_null() {
        None
    } else {
        let o = raw
            .as_object()
            .filter(|o| {
                o.len()
                    == 9 + usize::from(o.contains_key("boundary"))
                        + usize::from(o.contains_key("markers"))
                        + usize::from(o.contains_key("markerTtls"))
            })
            .ok_or(RequestCacheDecodeError::InvalidFingerprint)?;
        let h = |key| {
            o.get(key)
                .ok_or(RequestCacheDecodeError::MissingHash)
                .and_then(parse_hash)
        };
        let count = o
            .get("inputItems")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(RequestCacheDecodeError::InvalidInputCount)?;
        let prefixes = o
            .get("prefixes")
            .and_then(Value::as_array)
            .filter(|items| items.len() <= MAX_PREFIX_ITEMS)
            .ok_or(RequestCacheDecodeError::PrefixBound)?
            .iter()
            .map(parse_hash)
            .collect::<Result<Vec<_>, _>>()?;
        let markers = o.get("markers").map(parse_hash).transpose()?;
        let boundary = match o.get("boundary") {
            None => None,
            Some(value) => {
                let pair = value
                    .as_array()
                    .filter(|a| a.len() == 2)
                    .ok_or(RequestCacheDecodeError::InvalidFingerprint)?;
                let n = pair[0]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or(RequestCacheDecodeError::InvalidInputCount)?;
                Some((n, parse_hash(&pair[1])?))
            }
        };
        let marker_ttls = o.get("markerTtls").map(parse_hash).transpose()?;
        Some(
            RequestCacheFingerprint::new(
                RequestComponents {
                    target: h("target")?,
                    cache_key: h("cacheKey")?,
                    routing: h("routing")?,
                    tools: h("tools")?,
                    instructions: h("instructions")?,
                    options: h("options")?,
                    input: h("input")?,
                },
                prefixes,
                count,
            )
            .ok_or(RequestCacheDecodeError::PrefixCountMismatch)?
            .with_diagnostics(boundary, markers, marker_ttls)
            .ok_or(RequestCacheDecodeError::InvalidFingerprint)?,
        )
    };
    Ok(RequestCacheFact {
        attempt,
        step,
        fingerprint,
    })
}

pub fn decode(value: &Value) -> Result<RequestCacheFact, RequestCacheDecodeError> {
    let object = value
        .as_object()
        .filter(|o| o.len() == 3)
        .ok_or(RequestCacheDecodeError::InvalidFact)?;
    decode_core(object)
}

pub fn decode_v2(value: &Value) -> Result<RequestCacheFactV2, RequestCacheDecodeError> {
    let object = value
        .as_object()
        .ok_or(RequestCacheDecodeError::InvalidFact)?;
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "attempt"
                | "step"
                | "fingerprint"
                | "boundaryReason"
                | "wireBytes"
                | "stablePrefixBytes"
                | "compilerMode"
        )
    }) {
        return Err(RequestCacheDecodeError::InvalidFact);
    }
    let fact = decode_core(object)?;
    let boundary_reason = match object.get("boundaryReason") {
        None => None,
        Some(raw) => Some(
            raw.as_str()
                .ok_or(RequestCacheDecodeError::InvalidBoundaryReason)?
                .parse::<PrefixBoundaryReason>()
                .map_err(|_| RequestCacheDecodeError::InvalidBoundaryReason)?,
        ),
    };
    let wire_bytes = match object.get("wireBytes") {
        None => None,
        Some(raw) => Some(
            raw.as_u64()
                .ok_or(RequestCacheDecodeError::InvalidWireBytes)?,
        ),
    };
    let stable_prefix_bytes = match object.get("stablePrefixBytes") {
        None => None,
        Some(raw) => Some(
            raw.as_u64()
                .ok_or(RequestCacheDecodeError::InvalidStablePrefixBytes)?,
        ),
    };
    let compiler_mode = match object.get("compilerMode") {
        None => None,
        Some(raw) => Some(
            raw.as_str()
                .ok_or(RequestCacheDecodeError::InvalidCompilerMode)?
                .parse::<ContextCompilerMode>()
                .map_err(|_| RequestCacheDecodeError::InvalidCompilerMode)?,
        ),
    };
    Ok(RequestCacheFactV2 {
        fact,
        boundary_reason,
        wire_bytes,
        stable_prefix_bytes,
        compiler_mode,
    })
}

pub fn decode_versioned(
    version: u32,
    value: &Value,
) -> Result<RequestCacheFactV2, RequestCacheDecodeError> {
    match version {
        1 => decode(value).map(RequestCacheFactV2::from_v1),
        2 => decode_v2(value),
        _ => Err(RequestCacheDecodeError::UnsupportedVersion),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fact(items: u32) -> Result<RequestCacheFact, Box<dyn std::error::Error>> {
        let components = RequestComponents {
            target: [1; 32],
            cache_key: [2; 32],
            routing: [3; 32],
            tools: [4; 32],
            instructions: [5; 32],
            options: [6; 32],
            input: [7; 32],
        };
        Ok(RequestCacheFact {
            attempt: PhysicalAttemptId::new("request-cache-fixture").ok_or("attempt")?,
            step: StepNumber::new(1).ok_or("step")?,
            fingerprint: Some(
                RequestCacheFingerprint::new(
                    components,
                    vec![[8; 32]; (items as usize).min(MAX_PREFIX_ITEMS)],
                    items,
                )
                .ok_or("fingerprint")?,
            ),
        })
    }
    #[test]
    fn bounded_hash_only_record_round_trips_and_refuses_content_fields(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fact = fact(600)?;
        let value = encode(&fact);
        assert_eq!(decode(&value)?, fact);
        assert!(value.to_string().len() < MAX_RECORD_BYTES);
        let mut extended = fact.clone();
        extended.fingerprint = fact.fingerprint.clone().ok_or("missing")?.with_diagnostics(
            Some((599, [9; 32])),
            Some([10; 32]),
            Some([11; 32]),
        );
        let mut checkpoint = encode(&extended);
        assert!(checkpoint.to_string().len() < MAX_RECORD_BYTES);
        assert_eq!(decode(&checkpoint)?, extended);
        checkpoint["fingerprint"]["boundary"][0] = json!(600);
        assert!(decode(&checkpoint).is_err());
        let mut invalid = value.clone();
        invalid["fingerprint"]["instructions"] = json!("private message text");
        assert!(decode(&invalid).is_err());
        invalid = value.clone();
        invalid["message"] = json!("private message text");
        assert!(decode(&invalid).is_err());
        invalid = value.clone();
        invalid["fingerprint"]["prefixes"]
            .as_array_mut()
            .ok_or("prefixes")?
            .push(json!(hash_hex(&[8; 32])));
        assert!(decode(&invalid).is_err());
        invalid = value;
        invalid["fingerprint"]["inputItems"] = json!(0);
        assert!(decode(&invalid).is_err());
        Ok(())
    }
    #[test]
    fn explicit_unavailable_is_distinct_from_missing_or_empty(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut fact = fact(0)?;
        let empty = encode(&fact);
        fact.fingerprint = None;
        let unavailable = encode(&fact);
        assert_ne!(empty, unavailable);
        assert_eq!(decode(&unavailable)?, fact);
        assert!(decode(&json!({"attempt":"a","step":1})).is_err());
        Ok(())
    }

    #[test]
    fn v2_round_trips_strict_metadata_and_refuses_text_or_unknown_fields(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let v1 = fact(3)?;
        let v2 = RequestCacheFactV2 {
            fact: v1.clone(),
            boundary_reason: Some(PrefixBoundaryReason::Compaction),
            wire_bytes: Some(12_345),
            stable_prefix_bytes: Some(8_000),
            compiler_mode: Some(ContextCompilerMode::Compiler),
        };
        let encoded_v2 = encode_v2(&v2);
        assert_eq!(decode_versioned(2, &encoded_v2)?, v2);
        assert_eq!(encoded_v2["compilerMode"], json!("compiler"));
        assert_eq!(
            decode_versioned(1, &encode(&v1))?,
            RequestCacheFactV2::from_v1(v1)
        );
        assert!(decode(&encoded_v2).is_err());
        assert!(decode_versioned(3, &encoded_v2).is_err());

        for mutate in [
            |v: &mut Value| v["boundaryReason"] = json!("freeform prose"),
            |v: &mut Value| v["wireBytes"] = json!(-1),
            |v: &mut Value| v["stablePrefixBytes"] = json!("8000"),
            |v: &mut Value| v["compilerMode"] = json!("bogus"),
            |v: &mut Value| v["compilerMode"] = Value::Null,
            |v: &mut Value| v["prompt"] = json!("secret"),
        ] {
            let mut bad = encoded_v2.clone();
            mutate(&mut bad);
            assert!(decode_v2(&bad).is_err());
        }
        Ok(())
    }
}
