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

/// Zero-allocation envelope view of a JSON-RPC frame for HTTP transport routing.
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
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(self.default)
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<T, A::Error> {
        while map
            .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
            .is_some()
        {}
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
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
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
                            let _: serde::de::IgnoredAny = map.next_value()?;
                            envelope.has_reply = true;
                        }
                        EnvelopeKey::Other => {
                            let _: serde::de::IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(envelope)
            }
        }
        deserializer.deserialize_any(EnvelopeVisitor)
    }
}
