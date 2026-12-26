use super::HttpError;
use serde_json::Value;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutboundMethod {
    Initialize,
    Initialized,
    Catalog,
    Other,
}

/// Low-allocation envelope view of a JSON-RPC frame for HTTP transport routing.
/// Avoids building a `Value` tree for `params`/`result`/`error` while retaining
/// full JSON validation; string or composite `id` values still allocate.
#[derive(Debug, Default)]
pub(crate) struct JsonRpcEnvelope {
    pub(crate) is_object: bool,
    pub(crate) jsonrpc_2_0: bool,
    pub(crate) method: Option<OutboundMethod>,
    pub(crate) id: Option<Value>,
    pub(crate) has_reply: bool,
}

impl JsonRpcEnvelope {
    pub(crate) fn parse(frame: &[u8]) -> Result<Self, HttpError> {
        serde_json::from_slice(frame).map_err(|_| HttpError::Protocol)
    }
}

/// Zero-allocation strict JSON value skipper that delegates through
/// `deserialize_any` so UTF-8, surrogate pairs, 128-level recursion limits,
/// and numeric range checks match `serde_json::from_slice::<Value>`.
struct StrictSkip;

impl<'de> serde::Deserialize<'de> for StrictSkip {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SkipVisitor;
        impl<'de> serde::de::Visitor<'de> for SkipVisitor {
            type Value = StrictSkip;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(StrictSkip)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(StrictSkip)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(StrictSkip)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(StrictSkip)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrictSkip)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(StrictSkip)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<StrictSkip>()?.is_some() {}
                Ok(StrictSkip)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map.next_entry::<StrictSkip, StrictSkip>()?.is_some() {}
                Ok(StrictSkip)
            }
        }
        deserializer.deserialize_any(SkipVisitor)
    }
}

enum EnvelopeKey {
    JsonRpc,
    Method,
    Id,
    Reply,
    Other,
}

impl<'de> serde::Deserialize<'de> for EnvelopeKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl serde::de::Visitor<'_> for KeyVisitor {
            type Value = EnvelopeKey;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object key")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(match value {
                    "jsonrpc" => EnvelopeKey::JsonRpc,
                    "method" => EnvelopeKey::Method,
                    "id" => EnvelopeKey::Id,
                    "result" | "error" => EnvelopeKey::Reply,
                    _ => EnvelopeKey::Other,
                })
            }
        }
        deserializer.deserialize_str(KeyVisitor)
    }
}

struct StrMatch<T> {
    default: T,
    on_str: fn(&str) -> T,
}

impl<'de, T> serde::de::DeserializeSeed<'de> for StrMatch<T> {
    type Value = T;
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<T, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de, T> serde::de::Visitor<'de> for StrMatch<T> {
    type Value = T;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }
    fn visit_bool<E>(self, _: bool) -> Result<T, E> {
        Ok(self.default)
    }
    fn visit_i64<E>(self, _: i64) -> Result<T, E> {
        Ok(self.default)
    }
    fn visit_u64<E>(self, _: u64) -> Result<T, E> {
        Ok(self.default)
    }
    fn visit_f64<E>(self, _: f64) -> Result<T, E> {
        Ok(self.default)
    }
    fn visit_unit<E>(self) -> Result<T, E> {
        Ok(self.default)
    }
    fn visit_str<E>(self, value: &str) -> Result<T, E> {
        Ok((self.on_str)(value))
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<T, A::Error> {
        while seq.next_element::<StrictSkip>()?.is_some() {}
        Ok(self.default)
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<T, A::Error> {
        while map.next_entry::<StrictSkip, StrictSkip>()?.is_some() {}
        Ok(self.default)
    }
}

impl<'de> serde::Deserialize<'de> for JsonRpcEnvelope {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnvelopeVisitor;
        impl<'de> serde::de::Visitor<'de> for EnvelopeVisitor {
            type Value = JsonRpcEnvelope;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON-RPC frame")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(JsonRpcEnvelope::default())
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(JsonRpcEnvelope::default())
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(JsonRpcEnvelope::default())
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(JsonRpcEnvelope::default())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(JsonRpcEnvelope::default())
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(JsonRpcEnvelope::default())
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<StrictSkip>()?.is_some() {}
                Ok(JsonRpcEnvelope::default())
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut envelope = JsonRpcEnvelope {
                    is_object: true,
                    ..JsonRpcEnvelope::default()
                };
                while let Some(key) = map.next_key::<EnvelopeKey>()? {
                    match key {
                        EnvelopeKey::JsonRpc => {
                            envelope.jsonrpc_2_0 = map.next_value_seed(StrMatch {
                                default: false,
                                on_str: |value| value == "2.0",
                            })?;
                        }
                        EnvelopeKey::Method => {
                            envelope.method = Some(map.next_value_seed(StrMatch {
                                default: OutboundMethod::Other,
                                on_str: |value| match value {
                                    "initialize" => OutboundMethod::Initialize,
                                    "notifications/initialized" => OutboundMethod::Initialized,
                                    "tools/list"
                                    | "resources/list"
                                    | "resources/templates/list"
                                    | "prompts/list" => OutboundMethod::Catalog,
                                    _ => OutboundMethod::Other,
                                },
                            })?);
                        }
                        EnvelopeKey::Id => {
                            envelope.id = Some(map.next_value()?);
                        }
                        EnvelopeKey::Reply => {
                            let _: StrictSkip = map.next_value()?;
                            envelope.has_reply = true;
                        }
                        EnvelopeKey::Other => {
                            let _: StrictSkip = map.next_value()?;
                        }
                    }
                }
                Ok(envelope)
            }
        }
        deserializer.deserialize_any(EnvelopeVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strict_skip_matches_serde_json_value_rejections() {
        let deep_ok = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}0{}}}",
            "[".repeat(126),
            "]".repeat(126)
        );
        let deep_err = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}0{}}}",
            "[".repeat(127),
            "]".repeat(127)
        );
        assert!(serde_json::from_slice::<Value>(deep_ok.as_bytes()).is_ok());
        assert!(JsonRpcEnvelope::parse(deep_ok.as_bytes()).is_ok());
        assert!(serde_json::from_slice::<Value>(deep_err.as_bytes()).is_err());
        assert!(matches!(
            JsonRpcEnvelope::parse(deep_err.as_bytes()),
            Err(HttpError::Protocol)
        ));

        let invalid_cases: [&[u8]; 9] = [
            // Raw invalid UTF-8 in skipped value and nested skipped key
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"\xff\"}",
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"\xff\":1}}",
            // Lone UTF-16 surrogates in skipped value and nested skipped key
            br#"{"jsonrpc":"2.0","id":1,"result":"\uD800"}"#,
            br#"{"jsonrpc":"2.0","id":1,"result":"\uDC00"}"#,
            br#"{"jsonrpc":"2.0","id":1,"result":{"\uD800":1}}"#,
            // Out-of-range floats in skipped value and nested method/jsonrpc field
            br#"{"jsonrpc":"2.0","id":1,"result":1e400}"#,
            br#"{"jsonrpc":"2.0","id":1,"params":{"big":1e999}}"#,
            br#"{"jsonrpc":[1e400],"id":1,"method":"ping"}"#,
            // Trailing tokens
            br#"{"jsonrpc":"2.0","id":1,"result":{}} trailing"#,
        ];
        for bytes in invalid_cases {
            assert!(
                serde_json::from_slice::<Value>(bytes).is_err(),
                "fixture should fail Value parse: {bytes:?}"
            );
            assert!(
                matches!(JsonRpcEnvelope::parse(bytes), Err(HttpError::Protocol)),
                "envelope should reject invalid JSON: {bytes:?}"
            );
        }
    }

    #[test]
    fn envelope_parses_non_objects_duplicates_and_id_variants() -> Result<(), HttpError> {
        for raw in [
            b"[]".as_slice(),
            b"42",
            b"\"text\"",
            b"null",
            b"true",
            b"[1,{\"a\":2}]",
        ] {
            let env = JsonRpcEnvelope::parse(raw)?;
            assert!(!env.is_object);
            assert!(!env.jsonrpc_2_0);
            assert!(env.method.is_none());
            assert!(env.id.is_none());
            assert!(!env.has_reply);
        }

        // Duplicate top-level keys follow last-wins semantics like serde_json::Value.
        let dup = JsonRpcEnvelope::parse(
            br#"{"jsonrpc":"2.0","jsonrpc":"1.0","method":"initialize","method":"tools/list","id":1,"id":2}"#,
        )?;
        assert!(dup.is_object);
        assert!(!dup.jsonrpc_2_0);
        assert_eq!(dup.method, Some(OutboundMethod::Catalog));
        assert_eq!(dup.id, Some(json!(2)));

        // Distinguish explicit `"id": null` from missing `"id"`.
        let null_id = JsonRpcEnvelope::parse(br#"{"jsonrpc":"2.0","id":null,"result":{}}"#)?;
        assert_eq!(null_id.id, Some(Value::Null));
        assert!(null_id.has_reply);
        let no_id =
            JsonRpcEnvelope::parse(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)?;
        assert!(no_id.id.is_none());
        assert_eq!(no_id.method, Some(OutboundMethod::Initialized));

        for (raw, expected) in [
            (
                br#"{"jsonrpc":"2.0","id":7,"result":{}}"#.as_slice(),
                json!(7),
            ),
            (
                br#"{"jsonrpc":"2.0","id":1.5,"result":{}}"#.as_slice(),
                json!(1.5),
            ),
            (
                br#"{"jsonrpc":"2.0","id":"req-9","error":{"code":-1}}"#.as_slice(),
                json!("req-9"),
            ),
        ] {
            let env = JsonRpcEnvelope::parse(raw)?;
            assert_eq!(env.id, Some(expected));
            assert!(env.has_reply);
        }
        Ok(())
    }
}
