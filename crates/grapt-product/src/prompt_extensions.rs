//! Compose bounded prompt metadata and attachment references.
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PromptExtensionError {
    #[error("prompt agents content is not composed")]
    AgentsNotComposed,
    #[error("prompt metadata must be an object")]
    MetadataNotObject,
    #[error("prompt metadata is not composed")]
    MetadataNotComposed,
    #[error("prompt files must be an array")]
    FilesNotArray,
    #[error("prompt file URI is absent")]
    MissingFileUri,
    #[error("image attachment name exceeds its bound or contains control characters")]
    InvalidImageName,
    #[error("prompt plus file references exceeds its text bound")]
    TextBoundExceeded,
}

pub(crate) fn compose_prompt_extensions(
    request: &Value,
    mut text: String,
) -> Result<String, PromptExtensionError> {
    if request
        .get("agents")
        .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
    {
        return Err(PromptExtensionError::AgentsNotComposed);
    }
    if let Some(metadata) = request.get("metadata") {
        let fields = metadata
            .as_object()
            .ok_or(PromptExtensionError::MetadataNotObject)?;
        if fields.is_empty()
            || fields
                .keys()
                .any(|key| !matches!(key.as_str(), "origin" | "maxSteps" | "backgroundTimeoutMs"))
            || fields
                .get("origin")
                .is_some_and(|origin| origin.as_str() != Some("seat-startup"))
        {
            return Err(PromptExtensionError::MetadataNotComposed);
        }
    }
    if request.get("files").is_some_and(|value| !value.is_array()) {
        return Err(PromptExtensionError::FilesNotArray);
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
            .ok_or(PromptExtensionError::MissingFileUri)?;
        if uri.starts_with("data:image/") {
            let name = file.get("name").and_then(Value::as_str).unwrap_or("image");
            if name.len() > 256 || name.chars().any(char::is_control) {
                return Err(PromptExtensionError::InvalidImageName);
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
        .map_err(|_| PromptExtensionError::TextBoundExceeded)
}
