//! Primitives the native request projectors share.
use serde_json::Value;

/// A JSON object that takes its values. `json!` serializes every interpolated
/// expression by reference, so an owned tree or image string would be copied.
pub(crate) fn object<const N: usize>(fields: [(&str, Value); N]) -> Value {
    let fields = fields.into_iter();
    Value::Object(fields.map(|(key, value)| (key.to_owned(), value)).collect())
}

/// One message whose content is a list of blocks or parts.
pub(crate) fn message(role: &str, content: Vec<Value>) -> Value {
    object([("role", role.into()), ("content", Value::Array(content))])
}

/// One assistant function call in the chat shape, its arguments as JSON text.
pub(crate) fn function_call(id: &str, name: String, arguments: String) -> Value {
    let function = object([("name", name.into()), ("arguments", arguments.into())]);
    object([
        ("id", id.into()),
        ("type", "function".into()),
        ("function", function),
    ])
}

/// Native function names are bounded; durable tool names remain unchanged.
/// A name with a byte that is neither alphanumeric nor in `punctuation`, the
/// protocol's own allowance, goes out as a stable alias.
pub(crate) fn function_name(name: &str, punctuation: &[u8]) -> String {
    if name.len() <= 64
        && name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || punctuation.contains(&b))
    {
        return name.to_owned();
    }
    use sha2::Digest;
    let digest = sha2::Sha256::digest(name.as_bytes());
    let mut alias = String::from("tool_");
    for byte in &digest[..24] {
        use std::fmt::Write;
        let _ = write!(&mut alias, "{byte:02x}");
    }
    alias
}
