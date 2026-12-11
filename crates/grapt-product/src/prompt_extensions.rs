//! Compose bounded prompt metadata and attachment references.
use serde_json::Value;

pub(crate) fn compose_prompt_extensions(
    request: &Value,
    mut text: String,
) -> Result<String, String> {
    if request
        .get("agents")
        .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
    {
        return Err("prompt agents content is not composed".to_owned());
    }
    if let Some(metadata) = request.get("metadata") {
        let fields = metadata
            .as_object()
            .ok_or("prompt metadata must be an object")?;
        if fields.is_empty()
            || fields
                .keys()
                .any(|key| !matches!(key.as_str(), "origin" | "maxSteps"))
            || fields
                .get("origin")
                .is_some_and(|origin| origin.as_str() != Some("seat-startup"))
        {
            return Err("prompt metadata is not composed".to_owned());
        }
    }
    if request.get("files").is_some_and(|value| !value.is_array()) {
        return Err("prompt files must be an array".to_owned());
    }
    let files = request
        .get("files")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let image_only = text.trim().is_empty()
        && !files.is_empty()
        && files.iter().all(|file| {
            file.get("uri")
                .and_then(Value::as_str)
                .is_some_and(|uri| uri.starts_with("data:image/"))
        });
    if image_only {
        text.clear();
    }
    for file in files {
        let uri = file
            .get("uri")
            .and_then(Value::as_str)
            .ok_or_else(|| "prompt file URI is absent".to_owned())?;
        if uri.starts_with("data:image/") {
            let name = file.get("name").and_then(Value::as_str).unwrap_or("image");
            if name.len() > 256 || name.chars().any(char::is_control) {
                return Err(
                    "image attachment name exceeds its bound or contains control characters".into(),
                );
            }
            if !image_only {
                text.push_str("\n\n[Image attached: ");
                text.push_str(name);
                text.push(']');
            }
            continue;
        }
        let name = file
            .get("name")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("attachment");
        text.push_str("\n\n[ACP attachment: ");
        text.push_str(name);
        text.push_str("]\n");
        text.push_str(uri);
    }
    grapt_api::wire::PromptText::try_new(text.clone())
        .map(|_| text)
        .map_err(|_| "prompt plus file references exceeds its text bound".to_owned())
}
